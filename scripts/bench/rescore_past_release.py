#!/usr/bin/env python3
"""Measure a past release's own detection code with today's harness and scorer.

A benchmark docs change compares releases, so every release it shows has to be
scored the same way. A release tagged before a scorer feature existed (v0.14.0
predates `--scored-labels`) cannot be re-run with its own harness under the new
contract. This driver keeps the release's detection code and swaps only the
measuring side:

* the benchmark binary is the release's own `clean_for_bench`, built from its
  own commit with its own feature set, and runs from its own checkout;
* the corpus, sampling, scored-label contract, response validation and scoring
  are today's (`gaze_bench_score`, `run_no_opf_benchmark` helpers), with one
  recorded exception: `--manifest-actions tokenize` checks trace/manifest
  agreement under the rule a pre-v0.15 binary was built against (redactions
  were not manifest entries yet). The leak math is unchanged by it.

The scorecard records the release checkout as `gaze` (it must be clean, so the
row stays reproducible) and the harness commit, driver and binary digest under
`runner_provenance`. Record it with
`render_benchmark_doc.py --append-contract-result`.

    uv run --project scripts/bench python scripts/bench/rescore_past_release.py \\
      --release-root <checkout of the release's measured commit> \\
      --build \\
      --binary-profile debug \\
      --configs rule-floor-extended,pass2-ner,full-stack-kiji-resolve \\
      --model-env GAZE_KIJI_DISTILBERT_MODEL_DIR=<model-cache>/kiji-distilbert \\
      --model-bundle kiji-distilbert=<model-cache>/kiji-distilbert=<SHA256SUMS digest> \\
      --manifest-actions tokenize \\
      --output target/bench-data/past-release/scorecard-v4.json

Capture each release once; use `rescore.py` on its observation record for every
contract. Independent contract captures require `--cross-check`.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))

import dataiku_en_de_gaze_bench as dataiku  # noqa: E402
import agentic_layers as agentic  # noqa: E402
import gaze_bench_score as score  # noqa: E402
import scorecard_record as records  # noqa: E402
import subject_build
import benchmark_cache
import capture_identity
import past_capture
import stage_timing as stages
import benchmark_spec  # noqa: E402
import run_no_opf_benchmark as runner  # noqa: E402

HARNESS_ROOT = Path(__file__).resolve().parents[2]


class PastReleaseError(Exception):
    """Raised for an input that would make the measurement unreproducible."""


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def policy_provenance(policy: Path | None, harness_root: Path) -> dict[str, str] | None:
    if policy is None:
        return None
    digest = _sha256(policy)
    resolved = policy.resolve()
    if resolved.is_relative_to(harness_root.resolve()) or resolved.is_relative_to(Path.home().resolve()):
        portable = runner.portable_repo_path(harness_root, resolved)
    else:
        portable = f"policy-sha256:{digest}"
    return {"path": portable, "sha256": digest}


def policy_dependencies(policy: Path | None, release_root: Path) -> dict[str, object] | None:
    if policy is None:
        return None
    try:
        return agentic.policy_dependency_provenance(policy, release_root)
    except agentic.LayerError as error:
        raise PastReleaseError(f"policy dependencies: {error}") from error


def _key_value(value: str, flag: str) -> tuple[str, str]:
    key, sep, rest = value.partition("=")
    if not sep or not key or not rest:
        raise PastReleaseError(f"{flag} expects KEY=VALUE, got {value!r}")
    return key, rest


def model_bundle(value: str) -> dict[str, object]:
    """`model_id=<dir>=<expected SHA256SUMS digest>`, verified on disk."""
    parts = value.split("=")
    if len(parts) != 3:
        raise PastReleaseError(f"--model-bundle expects ID=DIR=SHA256, got {value!r}")
    model_id, directory, expected = parts
    sums = Path(directory).expanduser() / "SHA256SUMS"
    if not sums.is_file():
        raise PastReleaseError(f"{model_id}: {sums} is missing")
    observed = _sha256(sums)
    if observed != expected:
        raise PastReleaseError(
            f"{model_id}: SHA256SUMS digest {observed} does not match the pinned {expected}"
        )
    return {
        "model_id": model_id,
        "digest_kind": "SHA256SUMS",
        "expected_sha256": expected,
        "observed_sha256": observed,
    }


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--release-root", type=Path, required=True)
    subject = parser.add_mutually_exclusive_group(required=True)
    subject.add_argument("--binary", type=Path, help="external binary: exploratory capture only")
    subject.add_argument("--build", action="store_true", help="build the release subject for certification")
    parser.add_argument("--expected-producer-sha256", metavar="HEX",
                        help="with --build, require the selected executable to match this lowercase SHA-256 before measurement")
    parser.add_argument("--expected-validator-sha256", metavar="HEX",
                        help="pin the shared release validator for the same private-copy capture")
    parser.add_argument("--binary-profile", choices=("debug", "release"), required=True)
    parser.add_argument("--release-tag", help="exact tag required for verified reuse")
    parser.add_argument("--cache-dir", type=Path)
    parser.add_argument("--no-cache", action="store_true")
    parser.add_argument("--configs", required=True)
    parser.add_argument("--policy", type=Path, help="policy for the policy-file config")
    parser.add_argument("--agentic-layers", action="store_true", help="measure generated layers too")
    parser.add_argument("--agentic-scored-labels", type=Path)
    parser.add_argument("--model-env", action="append", default=[])
    parser.add_argument("--model-bundle", action="append", default=[])
    parser.add_argument(
        "--scored-labels",
        type=Path,
        help="scored-label contract file; omitted means contract v1 (every label)",
    )
    parser.add_argument("--seed", type=int, default=20260710)
    parser.add_argument("--threshold", type=float, default=0.3)
    parser.add_argument("--warmups", type=int, default=runner.DEFAULT_WARMUPS)
    parser.add_argument(
        "--dataset", type=Path, default=Path("target/bench-data/dataiku-en-de/test.parquet")
    )
    parser.add_argument("--model-dir", type=Path, default=runner.DEFAULT_DAVLAN_MODEL)
    parser.add_argument(
        "--manifest-actions",
        choices=("tokenize,redact", "tokenize"),
        default="tokenize,redact",
        help=(
            "trace actions the release recorded as manifest entries; `tokenize` "
            "for releases built before redactions joined the manifest (v0.14.0)"
        ),
    )
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--max-documents",
        type=int,
        help="smoke check only: a sampled run is never recorded as a release row",
    )
    parser.add_argument(
        "--cross-check", action="store_true",
        help="explicit independent contract capture for replay-equivalence checks only",
    )
    args = parser.parse_args(argv)
    if args.expected_producer_sha256 is not None and not args.build:
        parser.error("--expected-producer-sha256 requires --build")
    if (args.expected_producer_sha256 is None) != (args.expected_validator_sha256 is None):
        parser.error("pinned execution requires both producer and validator SHA-256")
    if (args.scored_labels is not None or args.agentic_scored_labels is not None) and not args.cross_check:
        parser.error("capture once, then use rescore.py; independent capture requires --cross-check")
    return args


def run(args: argparse.Namespace) -> Path:
    output = args.output.resolve()
    with stages.session(output.parent / "run-evidence.json", scorecard=output,
                        record=output.with_name("observations-v1.jsonl.gz")):
        if args.expected_producer_sha256 is not None:
            with tempfile.TemporaryDirectory(prefix="gaze-capture-") as private:
                return _run(args, Path(private))
        return _run(args)


def _run(args: argparse.Namespace, private: Path | None = None) -> Path:
    benchmark_spec.require_runtime()
    configs = tuple(c for c in args.configs.split(",") if c)
    if not configs or any("opf" in c.lower() for c in configs):
        raise PastReleaseError("configs must be non-empty and OPF-free")
    if ("policy-file" in configs) != (args.policy is not None):
        raise PastReleaseError("policy-file requires --policy, and --policy requires policy-file")
    policy = args.policy.resolve() if args.policy is not None else None
    if policy is not None and not policy.is_file():
        raise PastReleaseError(f"policy is missing: {policy}")
    # Read before anything runs: the scorecard names the harness that scored it,
    # not whatever the checkout holds when the run ends.
    harness = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=HARNESS_ROOT, check=True, text=True,
        capture_output=True,
    ).stdout.strip()
    release_root = args.release_root.resolve()
    status = subprocess.run(
        ["git", "status", "--porcelain"], cwd=release_root, check=True, text=True,
        capture_output=True,
    ).stdout
    if status.strip():
        raise PastReleaseError(f"release checkout is dirty: {release_root}")
    # The scorecard stamps the harness commit; an uncommitted scorer edit would
    # be credited to a commit that does not contain it.
    harness_status = subprocess.run(
        ["git", "status", "--porcelain"], cwd=HARNESS_ROOT, check=True, text=True,
        capture_output=True,
    ).stdout
    if harness_status.strip():
        raise PastReleaseError(f"harness checkout is dirty: {HARNESS_ROOT}")
    if args.build:
        binary, build_receipt = subject_build.build(
            release_root, configs, release=args.binary_profile == "release", builder=subject_build.cargo_build_binary)
    else:
        binary = args.binary.resolve()
        build_receipt = subject_build.unqualified("external_binary")
    if not binary.is_file():
        raise PastReleaseError(f"release benchmark binary is missing: {binary}")
    tools = {}

    def pin_copy(role, source, pin):
        target = private / role / source.name
        target.parent.mkdir()
        shutil.copyfile(source, target)
        target.chmod(0o500)
        observed = score.sha256_file(target)
        tools[role] = {"expected_sha256": pin, "entry_sha256": observed}
        if observed != pin:
            raise PastReleaseError(f"{role} SHA-256 mismatch: expected {pin}, observed {observed}")
        return target

    if private is not None:
        binary = pin_copy("producer", binary, args.expected_producer_sha256)
        if build_receipt.get("binary_sha256") != args.expected_producer_sha256:
            raise PastReleaseError("producer SHA-256 mismatch in canonical build receipt")

    davlan = args.model_dir.expanduser().resolve()
    bundles = runner.validate_required_models(HARNESS_ROOT, davlan)
    bundles += [model_bundle(value) for value in args.model_bundle]
    dependency_provenance = policy_dependencies(policy, release_root)

    contract = runner.load_scored_label_contract(HARNESS_ROOT, args.scored_labels)
    dataset_path = runner.repo_path(HARNESS_ROOT, args.dataset)
    dataiku.verify_dataset(dataset_path)
    loaded_inputs = ({'dataset': _sha256(dataset_path),
                      'negative_corpus': _sha256(HARNESS_ROOT / runner.NEGATIVE_CORPUS)}
                     if args.build and args.release_tag else None)
    positives, dataiku_report = dataiku.load_documents(dataset_path)
    negatives, negative_report = runner.load_negative_documents(
        HARNESS_ROOT / runner.NEGATIVE_CORPUS
    )
    available = positives + negatives
    original_available = available
    documents, sampling_report = score.stratified_sample(
        available, args.max_documents, seed=args.seed
    )
    available = score.apply_scored_label_contract(available, contract)
    documents = score.apply_scored_label_contract(documents, contract)

    probe = runner.build_validator_probe(HARNESS_ROOT, release=True)
    if private is not None:
        probe = pin_copy("validator", probe, args.expected_validator_sha256)
    metadata, dataset_report = runner.composite_dataset_report(dataiku_report, negative_report)
    prepared = (
        agentic.prepare(HARNESS_ROOT, args.agentic_scored_labels)
        if args.agentic_layers else None
    )
    parameters = {
        "profile": "full" if args.max_documents is None else "sampled",
        "configs": list(configs), "binary_profile": args.binary_profile,
        "policy_sha256": _sha256(policy) if policy is not None else None,
        "max_documents": args.max_documents, "sampling_seed": args.seed,
        "ner_threshold": args.threshold, "warmup_count": args.warmups,
        "measured_repetitions": 1, "opf": False,
    }
    spec = benchmark_spec.resolve(
        HARNESS_ROOT, corpus_sha256=dataset_report["integrity"]["sha256"], seed=args.seed,
        available=original_available, prepared=prepared,
        profile=parameters["profile"], warmups=args.warmups, repetitions=1,
    )
    environment = runner.build_no_opf_environment(os.environ)
    for value in args.model_env:
        name, path = _key_value(value, "--model-env")
        environment[name] = str(Path(path).expanduser())
    # Match the environment run_config actually sends to the policy producer.
    environment["GAZE_NER_MODEL_DIR"] = str(davlan)
    environment["GAZE_NER_THRESHOLD"] = str(args.threshold)
    if policy is not None:
        environment["GAZE_BENCH_POLICY"] = str(policy)
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    output_record = output.with_name("observations-v1.jsonl.gz")
    cache_dir = runner.observation_cache_dir(HARNESS_ROOT, args.cache_dir)
    evidence = stages.CURRENT.get()

    def read_key():
        try:
            return past_capture.key(
                harness_root=HARNESS_ROOT, release_root=release_root, args=args,
                binary=binary, probe=probe, receipt=build_receipt, spec=spec,
                parameters=parameters, bundles=bundles, environment=environment,
                document_ids=[document.uid for document in documents]), None
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, agentic.LayerError) as error:
            return None, f"unresolved_release_inputs ({type(error).__name__}: {error})"

    cache_key, reason = ((None, "explicit_no_cache") if args.no_cache or private is not None else
                        (None, "external_binary") if not args.build else read_key())
    if cache_key is None:
        requested = reason in ("explicit_no_cache", "external_binary")
        print(f"{'observation cache bypassed' if requested else 'WARNING observation cache DISABLED'}: "
              f"{reason}; every document is captured live", file=sys.stderr)
    evidence.cache = {"status": "disabled" if cache_key is None else "miss",
                      "key_sha256": benchmark_cache.key_digest(cache_key) if cache_key else None,
                      "reason": reason}
    if cache_key is not None:
        if loaded_inputs != {name: cache_key['execution']['inputs']['files'][name]
                             for name in ('dataset', 'negative_corpus')}:
            raise PastReleaseError('corpus inputs changed after loading')
        status = benchmark_cache.restore_layers(cache_dir, cache_key, output_record)
        evidence.cache.update(status="hit" if status == "hit" else "miss", reason=status)
        if status == "hit":
            try:
                header, _ = records._read(output_record)
                records.rebind_reuse(output_record, spec, build_receipt["binary_sha256"], {
                    "runner_provenance": {**header["scorecard"]["runner_provenance"],
                                          "harness_revision": harness}})
                candidate = records.rescore(output_record, contract,
                    prepared.contract if prepared else None, max_workers=1)
                header, _ = records._read(output_record)
                past_capture.validate_binding(candidate, header, cache_key, version=args.release_tag)
                if read_key()[0] != cache_key:
                    raise ValueError("release_inputs_changed")
            except (records.RecordError, OSError, ValueError, KeyError, TypeError):
                evidence.cache.update(status="miss", reason="miss_replay")
                output_record.unlink(missing_ok=True)
            else:
                past_capture.write_key(output.parent, cache_key)
                runner.write_json(output, candidate)
                return output

    complete_measurements = score.collect_validator_measurements(
        probe, original_available, (document.uid for document in documents)
    )
    measurements = records.filter_measurements(complete_measurements, available)
    record_writer = records.RecordWriter(
        original_available, complete_measurements,
        corpus_sha256=dataset_report["integrity"]["sha256"], binary=binary,
        extra_documents=(
            [record.to_document() for record in agentic.generate(agentic.PUBLISHED_PARTITION)]
            if prepared is not None else []
        ),
        capture_protocol=benchmark_spec.capture_protocol(args),
        response_validation=benchmark_spec.response_validation(args),
        layer_contract=prepared.contract if prepared is not None else None,
    )
    runs = [
        score.run_config(
            release_root,
            binary,
            config,
            documents,
            davlan,
            None,
            None,
            None,
            args.threshold,
            output.parent / "logs",
            base_environment=environment,
            warmup_count=args.warmups,
            validator_measurements=measurements,
            replacing_actions=frozenset(args.manifest_actions.split(",")),
            policy_path=policy,
            record_document=(lambda config, document, response, measurements:
                record_writer.add("C", config, document, response, measurements)),
        )
        for config in configs
    ]
    dataset_report["validator_gold_census"] = score.validator_gold_census(
        available, measurements
    )
    card = score.assemble_scorecard(
        repo_root=release_root,
        dataset_metadata=metadata,
        dataset_report=dataset_report,
        sampling_report=sampling_report,
        parameters=parameters,
        runs=runs,
        scored_label_contract=score.scored_label_contract_report(contract, documents),
    )
    card["runner_provenance"] = {
        "entry_point": "scripts/bench/rescore_past_release.py",
        "method": (
            "release detection code, today's harness: the release's own "
            "clean_for_bench (built from the measured commit) scored by the "
            "harness commit below"
        ),
        "harness_revision": harness,
        "manifest_replacing_actions": sorted(args.manifest_actions.split(",")),
        "binary_sha256": record_writer.binary_sha256,
        "policy": policy_provenance(policy, HARNESS_ROOT),
        "profile": card["parameters"]["profile"],
        "model_bundles": bundles,
        "policy_dependencies": dependency_provenance,
        "hardware": platform.platform() + "; " + platform.processor(),
        "machine": capture_identity.machine_identity(),
        "warmup_count": args.warmups,
        "measured_repetitions": 1,
    }
    if prepared is not None:
        card["layers"] = runner.measure_agentic_layers(
            prepared=prepared,
            repo_root=release_root,
            binary=binary,
            validator_probe=probe,
            davlan_model=davlan,
            threshold=args.threshold,
            diagnostics_dir=output.parent / "logs",
            warmup_count=args.warmups,
            measured_repetitions=1,
            policy_path=policy,
            configs=configs,
            source_environment=environment,
            replacing_actions=frozenset(args.manifest_actions.split(",")),
            record_writer=record_writer,
        )
        card["layers"]["gold_validity"] = {
            "C": agentic.gold_validity_digest(documents, measurements)
        }
    card["subject_build"] = build_receipt
    if private is not None:
        with stages.measure("verify_execution_tools", tools=tools):
            for role, path in (("producer", binary), ("validator", probe)):
                tools[role]["exit_sha256"] = score.sha256_file(path)
            for role, receipt in tools.items():
                if receipt["exit_sha256"] != receipt["expected_sha256"]:
                    raise PastReleaseError(f"{role} SHA-256 mismatch at exit: {receipt}")
        card["runner_provenance"]["execution_tools"] = tools
    card["capture_protocol"] = benchmark_spec.capture_protocol(args)
    card["response_validation"] = benchmark_spec.response_validation(args)
    card["benchmark_spec"] = spec
    if cache_key is not None:
        if read_key()[0] != cache_key or record_writer.binary_sha256 != cache_key["binary_sha256"]:
            raise PastReleaseError("effective inputs changed during capture")
        card["capture_cache"] = benchmark_cache.provenance(cache_key)
        card["release_capture"] = past_capture.provenance(cache_key)
        past_capture.write_key(output.parent, cache_key)
    card["observation_record"] = record_writer.write(
        output.with_name("observations-v1.jsonl.gz"), card, add_reference=True
    )
    runner.write_json(output, card)
    if cache_key is not None:
        runner.store_observations_if_unchanged(cache_dir, cache_key, output_record, read_key)
    return output


def main(argv: Sequence[str] | None = None) -> int:
    try:
        print(f"rescore_past_release: wrote {run(parse_args(argv))}")
        return 0
    except (PastReleaseError, runner.CandidateError, score.ScoredLabelContractError, benchmark_spec.SpecError) as error:
        sys.stderr.write(f"rescore_past_release: {error}\n")
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
