#!/usr/bin/env python3
"""Canonical local Dataiku EN/DE plus A4 negative-corpus benchmark runner."""

from __future__ import annotations

import subject_build
import stage_timing as stages

import argparse
import copy
import functools
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping, Sequence

import agentic_layers as agentic
import benchmark_cache
import benchmark_spec
import capture_identity
import dataiku_en_de_gaze_bench as dataiku
import gaze_bench_score as score
import scorecard_record as records
import unit_cache


QUICK_DOCUMENTS = 256
DEFAULT_WARMUPS = 1
DEFAULT_MEASURED_REPETITIONS = 1
DEFAULT_PERFORMANCE_TOLERANCE_PERCENT = 20.0
BASELINE_CONFIRMATION = "I_HAVE_REVIEWED_FULL_RESULTS"
NEGATIVE_CORPUS = Path("crates/xtask/fixtures/negative_corpus/en_de_negative.jsonl")
NO_OPF_MODEL_CONFIG = Path("scripts/bench/no_opf_models.toml")
DEFAULT_DAVLAN_MODEL = Path("~/.local/share/gaze/models/davlan-mbert-ner-hrl")
DAVLAN_RUNTIME_ARTIFACTS = frozenset(
    {
        "config.json",
        "labels.json",
        "model.onnx",
        "special_tokens_map.json",
        "tokenizer.json",
        "tokenizer_config.json",
        "vocab.txt",
    }
)
DAVLAN_BUNDLE_SURFACE = DAVLAN_RUNTIME_ARTIFACTS | {"SHA256SUMS"}
OBSERVATION_ENVIRONMENT_KEYS = capture_identity.ENVIRONMENT_KEYS
OBSERVATION_ENVIRONMENT_PREFIXES = capture_identity.ENVIRONMENT_PREFIXES


class RunnerError(RuntimeError):
    code = "runner_error"


class ModelBundleError(RunnerError):
    code = "model_bundle_error"


class CandidateError(RunnerError):
    code = "candidate_error"


class BaselineError(RunnerError):
    code = "baseline_error"


class BaselineAcceptanceError(RunnerError):
    code = "baseline_acceptance_error"


class RepetitionMismatchError(RunnerError):
    code = "repetition_mismatch"


def validator_probe_binary(repo_root: Path, *, release: bool) -> Path:
    if not release:
        return score.validator_probe_binary(repo_root)
    return repo_root / score.VALIDATOR_PROBE_TARGET / "release" / "validator-recall-probe"


@stages.timed("build", role="validator")
def build_validator_probe(repo_root: Path, *, release: bool) -> Path:
    if not release:
        return score.build_validator_probe(repo_root)
    manifest = repo_root / score.VALIDATOR_PROBE_MANIFEST
    target_dir = repo_root / score.VALIDATOR_PROBE_TARGET
    subprocess.run(
        [
            "rustup",
            "run",
            "1.96.0",
            "cargo",
            "build",
            "--locked",
            "--release",
            "--manifest-path",
            str(manifest),
            "--target-dir",
            str(target_dir),
        ],
        cwd=repo_root,
        check=True,
    )
    binary = validator_probe_binary(repo_root, release=True)
    if not binary.is_file():
        raise FileNotFoundError(f"validator recall probe is missing: {binary}")
    return binary


@dataclass(frozen=True)
class ModelPin:
    model_id: str
    path: Path
    digest_kind: str
    expected_sha256: str
    hf_repo: str | None = None
    hf_commit: str | None = None
    runtime: str | None = None


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", choices=("quick", "full"))
    parser.add_argument("--seed", type=int, default=score.DEFAULT_SAMPLE_SEED)
    parser.add_argument("--quick-documents", type=int, default=QUICK_DOCUMENTS)
    parser.add_argument(
        "--dataset",
        type=Path,
        default=Path("target/bench-data/dataiku-en-de/test.parquet"),
    )
    parser.add_argument("--negative-corpus", type=Path, default=NEGATIVE_CORPUS)
    parser.add_argument(
        "--scored-labels",
        type=Path,
        help=(
            "scored-label contract file (e.g. "
            "docs/reference/benchmarks/scored-labels-v2.json); omitted means "
            "contract v1, which scores every corpus label"
        ),
    )
    parser.add_argument(
        "--agentic-scored-labels",
        type=Path,
        help=(
            "scored-label contract of the generated agentic layers A, D and R "
            f"(default {agentic.SCORED_LABELS_PATH.as_posix()})"
        ),
    )
    parser.add_argument(
        "--no-agentic-layers",
        action="store_true",
        help="skip agentic layers A, D and R, e.g. to reproduce an older scorecard",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=Path("target/bench-data/no-opf"),
    )
    parser.add_argument(
        "--model-dir",
        type=Path,
        default=Path(
            os.environ.get("GAZE_NER_MODEL_DIR", str(DEFAULT_DAVLAN_MODEL))
        ).expanduser(),
    )
    parser.add_argument("--threshold", type=float, default=0.3)
    parser.add_argument(
        "--policy", type=Path,
        help="run the policy-file cell using this gaze clean policy",
    )
    parser.add_argument("--warmups", type=int, default=DEFAULT_WARMUPS)
    parser.add_argument(
        "--measured-repetitions",
        type=int,
        default=DEFAULT_MEASURED_REPETITIONS,
    )
    parser.add_argument("--compare-baseline", type=Path)
    parser.add_argument("--accept-baseline", type=Path)
    parser.add_argument("--accept-baseline-confirm")
    parser.add_argument(
        "--performance-tolerance-percent",
        type=float,
        default=DEFAULT_PERFORMANCE_TOLERANCE_PERCENT,
    )
    parser.add_argument("--performance-gating", action="store_true")
    parser.add_argument("--no-download", action="store_true")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--release", action="store_true", help="use the optimized benchmark binary")
    parser.add_argument(
        "--cache-dir", type=Path,
        help="exact-key observation cache (default: shared checkout target/bench-data/cache)",
    )
    parser.add_argument("--no-cache", action="store_true",
                        help="measure without reading or writing the observation or per-document cache")
    parser.add_argument("--no-unit-reuse", action="store_true",
                        help="capture every document live and store no per-document responses")
    parser.add_argument("--unit-shadow", action="store_true",
                        help="with --no-cache: capture every document live, assemble the same record "
                             "from stored per-document responses, and fail unless both are byte-identical")
    parser.add_argument("--score-jobs", type=int, default=None, help="bounded observation replay workers (default: 4)")
    parser.add_argument(
        "--cross-check", action="store_true",
        help="explicit independent contract capture for replay-equivalence checks only",
    )
    args = parser.parse_args(argv)
    if args.unit_shadow and (not args.no_cache or args.no_unit_reuse):
        parser.error("--unit-shadow requires --no-cache and per-document reuse")
    if (args.scored_labels is not None or args.agentic_scored_labels is not None) and not args.cross_check:
        parser.error(
            "capture once without scoring-contract flags, then use rescore.py for every contract; "
            "independent capture requires --cross-check"
        )
    return args


def repo_path(repo_root: Path, path: Path) -> Path:
    return path if path.is_absolute() else repo_root / path


def portable_repo_path(repo_root: Path, path: Path) -> str:
    try:
        return path.resolve().relative_to(repo_root.resolve()).as_posix()
    except ValueError:
        return agentic.normalize_home_path(str(path))


def observation_environment_identity(source: Mapping[str, str]) -> dict[str, object]:
    selected = {
        key: value for key, value in sorted(build_no_opf_environment(source).items())
        if key in OBSERVATION_ENVIRONMENT_KEYS
        or key.startswith(OBSERVATION_ENVIRONMENT_PREFIXES)
    }
    payload = json.dumps(selected, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return {
        "variables": sorted(selected),
        "sha256": hashlib.sha256(payload).hexdigest(),
    }


def load_model_pins(repo_root: Path, davlan_path: Path) -> tuple[ModelPin]:
    no_opf_config_path = repo_root / NO_OPF_MODEL_CONFIG
    no_opf_raw = tomllib.loads(no_opf_config_path.read_text(encoding="utf-8"))
    try:
        pass2_ner = no_opf_raw["pass2_ner"]
        davlan_id = str(pass2_ner["id"])
        davlan_repo = str(pass2_ner["hf_repo"])
        davlan_commit = str(pass2_ner["hf_commit"])
        davlan_sha = str(pass2_ner["bundle_sha"])
        davlan_runtime = str(pass2_ner["runtime"])
        davlan_model_file = str(pass2_ner["model_file"])
        davlan_fetch_script = str(pass2_ner["fetch_script"])
        davlan_artifacts = frozenset(
            str(item) for item in pass2_ner["required_artifacts"]
        )
    except (KeyError, TypeError) as error:
        raise ModelBundleError(
            "required model pin is missing or invalid in "
            f"{no_opf_config_path}: {error}"
        ) from error
    if (
        davlan_id != "davlan-mbert-ner-hrl-onnx"
        or davlan_runtime != "onnxruntime"
        or davlan_model_file != "model.onnx"
        or davlan_fetch_script != "scripts/fetch/fetch-ner-model.sh"
        or davlan_artifacts != DAVLAN_RUNTIME_ARTIFACTS
    ):
        raise ModelBundleError(
            f"production pass2 NER contract is invalid in {no_opf_config_path}"
        )
    return (
        ModelPin(
            davlan_id,
            davlan_path,
            "SHA256SUMS",
            davlan_sha,
            hf_repo=davlan_repo,
            hf_commit=davlan_commit,
            runtime=davlan_runtime,
        ),
    )


def _validate_davlan_manifest_surface(pin: ModelPin) -> dict[str, object]:
    manifest = pin.path / "SHA256SUMS"
    if not manifest.is_file() or manifest.is_symlink():
        raise ModelBundleError(
            f"{pin.model_id}: required checksum manifest is missing or unsafe: "
            f"{manifest}; install the pinned local model bundle before running"
        )
    actual_manifest_sha = score.sha256_file(manifest)
    if actual_manifest_sha != pin.expected_sha256:
        raise ModelBundleError(
            f"{pin.model_id}: checksum manifest digest mismatch at {manifest}; "
            f"expected {pin.expected_sha256}, got {actual_manifest_sha}"
        )

    entries = list(pin.path.iterdir())
    actual_surface = {entry.name for entry in entries}
    if actual_surface != DAVLAN_BUNDLE_SURFACE:
        missing = sorted(DAVLAN_BUNDLE_SURFACE - actual_surface)
        unexpected = sorted(actual_surface - DAVLAN_BUNDLE_SURFACE)
        raise ModelBundleError(
            f"{pin.model_id}: unexpected bundle surface at {pin.path}; "
            f"missing={missing}, unexpected={unexpected}"
        )
    for entry in entries:
        if entry.is_symlink():
            raise ModelBundleError(
                f"{pin.model_id}: bundle surface contains a symlink: {entry}"
            )
        if not entry.is_file():
            raise ModelBundleError(
                f"{pin.model_id}: unexpected bundle surface entry: {entry}"
            )

    try:
        manifest_lines = manifest.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeError) as error:
        raise ModelBundleError(
            f"{pin.model_id}: cannot read checksum manifest {manifest}: {error}"
        ) from error
    listed_artifacts: list[tuple[str, str]] = []
    for line_number, line in enumerate(manifest_lines, start=1):
        fields = line.split()
        if (
            len(fields) != 2
            or len(fields[0]) != 64
            or any(character not in "0123456789abcdef" for character in fields[0])
        ):
            raise ModelBundleError(
                f"{pin.model_id}: malformed {manifest.name} line {line_number}"
            )
        expected, relative_raw = fields
        relative = Path(relative_raw)
        if relative.is_absolute() or ".." in relative.parts:
            raise ModelBundleError(
                f"{pin.model_id}: unsafe path in {manifest.name} line {line_number}"
            )
        listed_artifacts.append((relative_raw, expected))
    if (
        len(listed_artifacts) != len(DAVLAN_RUNTIME_ARTIFACTS)
        or {name for name, _ in listed_artifacts} != DAVLAN_RUNTIME_ARTIFACTS
    ):
        raise ModelBundleError(
            f"{pin.model_id}: {manifest.name} must list exactly the canonical "
            "seven ONNX runtime artifacts"
        )
    for relative_raw, expected in listed_artifacts:
        artifact = pin.path / relative_raw
        if not artifact.is_file() or artifact.is_symlink():
            raise ModelBundleError(
                f"{pin.model_id}: required artifact is missing or unsafe: {artifact}"
            )
        actual = score.sha256_file(artifact)
        if actual != expected:
            raise ModelBundleError(
                f"{pin.model_id}: artifact digest mismatch for {artifact}; "
                f"expected {expected}, got {actual}"
            )
    return {
        "model_id": pin.model_id,
        "hf_repo": pin.hf_repo,
        "hf_commit": pin.hf_commit,
        "runtime": pin.runtime,
        "digest_kind": pin.digest_kind,
        "bundle_sha": pin.expected_sha256,
        "expected_sha256": pin.expected_sha256,
        "observed_sha256": actual_manifest_sha,
        "verified_artifacts": len(listed_artifacts),
    }


def _validate_checksum_manifest(pin: ModelPin) -> dict[str, object]:
    manifest = pin.path / pin.digest_kind
    if not manifest.is_file():
        raise ModelBundleError(
            f"{pin.model_id}: required checksum manifest is missing: {manifest}; "
            "install the pinned local model bundle before running"
        )
    actual_manifest_sha = score.sha256_file(manifest)
    if actual_manifest_sha != pin.expected_sha256:
        raise ModelBundleError(
            f"{pin.model_id}: checksum manifest digest mismatch at {manifest}; "
            f"expected {pin.expected_sha256}, got {actual_manifest_sha}"
        )
    checked = 0
    for line_number, line in enumerate(
        manifest.read_text(encoding="utf-8").splitlines(), start=1
    ):
        if not line:
            continue
        fields = line.split()
        if len(fields) != 2 or len(fields[0]) != 64:
            raise ModelBundleError(
                f"{pin.model_id}: malformed {manifest.name} line {line_number}"
            )
        expected, relative_raw = fields
        relative = Path(relative_raw)
        if relative.is_absolute() or ".." in relative.parts:
            raise ModelBundleError(
                f"{pin.model_id}: unsafe path in {manifest.name} line {line_number}"
            )
        artifact = pin.path / relative
        if not artifact.is_file() or artifact.is_symlink():
            raise ModelBundleError(
                f"{pin.model_id}: required artifact is missing or unsafe: {artifact}"
            )
        actual = score.sha256_file(artifact)
        if actual != expected:
            raise ModelBundleError(
                f"{pin.model_id}: artifact digest mismatch for {artifact}; "
                f"expected {expected}, got {actual}"
            )
        checked += 1
    if checked == 0:
        raise ModelBundleError(f"{pin.model_id}: checksum manifest is empty")
    return {
        "model_id": pin.model_id,
        "digest_kind": pin.digest_kind,
        "expected_sha256": pin.expected_sha256,
        "observed_sha256": actual_manifest_sha,
        "verified_artifacts": checked,
    }


def validate_model_bundle(pin: ModelPin) -> dict[str, object]:
    if not pin.path.is_dir():
        raise ModelBundleError(
            f"{pin.model_id}: model directory does not exist: {pin.path}; "
            "install the pinned local model bundle before running"
        )
    if pin.model_id == "davlan-mbert-ner-hrl-onnx":
        if pin.path.is_symlink():
            raise ModelBundleError(
                f"{pin.model_id}: model directory is a symlink: {pin.path}"
            )
        return _validate_davlan_manifest_surface(pin)
    return _validate_checksum_manifest(pin)


def validate_required_models(
    repo_root: Path, davlan_path: Path
) -> list[dict[str, object]]:
    return [
        validate_model_bundle(pin) for pin in load_model_pins(repo_root, davlan_path)
    ]


def validate_gliner_dob_bundle(
    repo_root: Path, policy_path: Path, policy_data: dict[str, object]
) -> dict[str, object] | None:
    config = policy_data.get("dob_judge")
    if config is None:
        return None
    if not isinstance(config, dict) or not isinstance(config.get("enabled", False), bool):
        raise CandidateError("policy GLiNER DOB settings are invalid")
    if not config.get("enabled", False):
        return None
    model_dir = config.get("model_dir")
    if not isinstance(model_dir, str) or not model_dir:
        raise CandidateError("policy GLiNER DOB model_dir is missing or invalid")
    model_path = Path(model_dir).expanduser()
    if not model_path.is_absolute():
        model_path = policy_path.parent / model_path
    source_path = repo_root / "crates/gaze-recognizers/src/dob_judge.rs"
    try:
        source = source_path.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        raise ModelBundleError(f"GLiNER DOB pin source cannot be read: {error}") from error
    match = re.search(
        r'GLINER_DOB_BUNDLE_SHA256: &str =\s*"([0-9a-f]{64})"', source
    )
    if match is None:
        raise ModelBundleError("GLiNER DOB bundle pin is missing from recognizer source")
    return validate_model_bundle(
        ModelPin(
            "gliner-multi-pii-dob-int8",
            model_path.resolve(),
            "SHA256SUMS",
            match.group(1),
        )
    )


def load_negative_documents(
    path: Path,
) -> tuple[list[score.Document], dict[str, object]]:
    if not path.is_file():
        raise CandidateError(f"negative corpus is missing: {path}")
    documents: list[score.Document] = []
    languages: dict[str, int] = {}
    categories: dict[str, int] = {}
    for line_number, line in enumerate(
        path.read_text(encoding="utf-8").splitlines(), 1
    ):
        try:
            row = json.loads(line)
        except json.JSONDecodeError as error:
            raise CandidateError(
                f"negative corpus JSON is invalid at line {line_number}: {error}"
            ) from error
        if not isinstance(row, dict):
            raise CandidateError(f"negative corpus line {line_number} is not an object")
        uid = row.get("id")
        language = row.get("language")
        category = row.get("category")
        text = row.get("text")
        if not all(isinstance(value, str) and value for value in (uid, category, text)):
            raise CandidateError(
                f"negative corpus line {line_number} has invalid id/category/text"
            )
        if language not in {"en", "de"}:
            raise CandidateError(
                f"negative corpus line {line_number} has unsupported language {language!r}"
            )
        if row.get("oracle_spans") != []:
            raise CandidateError(
                f"negative corpus line {line_number} is not a negative-only fixture"
            )
        documents.append(
            score.Document(
                uid=uid,
                text=text,
                language=language,
                region="",
                source_dataset="gaze-a4-negative-corpus",
                spans=(),
                negative_category=category,
            )
        )
        languages[language] = languages.get(language, 0) + 1
        categories[category] = categories.get(category, 0) + 1
    if not documents:
        raise CandidateError("negative corpus contains no documents")
    return documents, {
        "documents": len(documents),
        "languages": dict(sorted(languages.items())),
        "categories": dict(sorted(categories.items())),
        "sha256": score.sha256_file(path),
    }


def composite_dataset_report(
    dataiku_report: Mapping[str, object], negative_report: Mapping[str, object]
) -> tuple[dict[str, object], dict[str, object]]:
    dataiku_integrity = dataiku_report["integrity"]
    assert isinstance(dataiku_integrity, dict)
    component_digests = {
        "dataiku": str(dataiku_integrity["sha256"]),
        "negative_corpus": str(negative_report["sha256"]),
    }
    composite_digest = hashlib.sha256(
        json.dumps(component_digests, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()
    metadata = {
        "repository": f"{dataiku.DATASET_REPO}+gaze",
        "revision": f"{dataiku.DATASET_REVISION}+a4-negative-v1",
        "file": f"{dataiku.DATASET_FILE}+{NEGATIVE_CORPUS.as_posix()}",
        "license": "Apache-2.0 + CC0-1.0 synthetic",
        "synthetic_only": True,
        "reserved_from_training": True,
        "selection_policy": "complete EN/DE holdout plus complete committed A4 negatives",
    }
    report = {
        "integrity": {
            "sha256": composite_digest,
            "component_sha256": component_digests,
        },
        "components": {
            "dataiku": copy.deepcopy(dict(dataiku_report)),
            "negative_corpus": copy.deepcopy(dict(negative_report)),
        },
    }
    return metadata, report


def load_scored_label_contract(
    repo_root: Path, path: Path | None
) -> score.ScoredLabelContract:
    if path is None:
        return score.SCORED_LABEL_CONTRACT_V1
    resolved = repo_path(repo_root, path)
    try:
        display = resolved.resolve().relative_to(repo_root.resolve()).as_posix()
    except ValueError:
        display = resolved.as_posix()
    try:
        return score.load_scored_label_contract(resolved, display_path=display)
    except score.ScoredLabelContractError as error:
        raise CandidateError(str(error)) from error


def build_no_opf_environment(source: Mapping[str, str]) -> dict[str, str]:
    def is_opf_key(key: str) -> bool:
        upper = key.upper()
        return (
            upper.startswith("OPF_")
            or upper.startswith("GAZE_OPF_")
            or "OPENAI_FILTER" in upper
        )

    return {key: value for key, value in source.items() if not is_opf_key(key)}


def execute_measurements(
    *,
    repo_root: Path,
    binary: Path,
    documents: Sequence[score.Document],
    davlan_model: Path,
    threshold: float,
    diagnostics_dir: Path,
    warmup_count: int,
    measured_repetitions: int,
    validator_measurements: Mapping[str, object] | None = None,
    source_environment: Mapping[str, str] | None = None,
    policy_path: Path | None = None,
    configs: Sequence[str] | None = None,
    replacing_actions: frozenset[str] = score.MANIFEST_REPLACING_ACTIONS,
    split_composite_source_ids: bool = False,
    record_writer: records.RecordWriter | None = None,
    record_layer: str = "C",
    units: unit_cache.UnitCache | None = None,
) -> tuple[list[dict[str, object]], list[dict[str, object]]]:
    if measured_repetitions <= 0:
        raise CandidateError("measured repetitions must be positive")
    if warmup_count < 0:
        raise CandidateError("warmup count must be non-negative")
    if configs is None:
        configs = ("policy-file",) if policy_path is not None else tuple(score.DEFAULT_CONFIGS)
    if any("opf" in config.lower() for config in configs):
        raise CandidateError("canonical no-OPF config set unexpectedly contains OPF")
    environment = build_no_opf_environment(source_environment or os.environ)
    repetition_runs: list[list[dict[str, object]]] = []
    provenance: list[dict[str, object]] = []
    for repetition in range(1, measured_repetitions + 1):
        current: list[dict[str, object]] = []
        for config in configs:
            with stages.labels(layer=record_layer, config=config, repetition=repetition), stages.measure("layer_capture"), stages.scoring():
                run = (functools.partial(unit_cache.run_config, units) if units is not None
                       else score.run_config)(
                    repo_root,
                    binary,
                    config,
                    documents,
                    davlan_model,
                    None,
                    None,
                    None,
                    threshold,
                    diagnostics_dir / f"repetition-{repetition}",
                    base_environment=environment,
                    warmup_count=warmup_count,
                    validator_measurements=validator_measurements,
                    policy_path=policy_path,
                    replacing_actions=replacing_actions,
                    split_composite_source_ids=split_composite_source_ids,
                    record_document=(
                        (lambda config, document, response, measurements:
                            record_writer.add(record_layer, config, document, response, measurements))
                        if record_writer is not None and repetition == 1 else None
                    ),
                )
            current.append(run)
        repetition_runs.append(current)
        provenance.append(
            {
                "repetition": repetition,
                "runs": [
                    {
                        "config": run["config"],
                        "cold_start_to_first_validated_response_ms": run["process"][
                            "cold_start_to_first_validated_response_ms"
                        ],
                        "warmup_count": run["process"]["warmup_count"],
                        "discarded_warmup_samples": run["process"][
                            "discarded_warmup_samples"
                        ],
                        "clean_ms": run["latency_ms"].get("clean_ms"),
                    }
                    for run in current
                ],
            }
        )
    canonical = repetition_runs[0]
    canonical_counts = {
        str(run["config"]): {
            "counts": score._run_correctness_counts(run),
            "scored_population": copy.deepcopy(run["scored_population"]),
            "failed_closed_population": copy.deepcopy(run["failed_closed_population"]),
        }
        for run in canonical
    }
    for repetition, runs in enumerate(repetition_runs[1:], start=2):
        counts = {
            str(run["config"]): {
                "counts": score._run_correctness_counts(run),
                "scored_population": copy.deepcopy(run["scored_population"]),
                "failed_closed_population": copy.deepcopy(
                    run["failed_closed_population"]
                ),
            }
            for run in runs
        }
        if counts != canonical_counts:
            raise RepetitionMismatchError(
                f"measured repetition {repetition} disagrees with repetition 1 "
                "on integer correctness counts or identified populations"
            )
    return canonical, provenance


def measure_agentic_layers(
    *,
    prepared: agentic.PreparedLayers,
    repo_root: Path,
    binary: Path,
    validator_probe: Path,
    davlan_model: Path,
    threshold: float,
    diagnostics_dir: Path,
    warmup_count: int,
    measured_repetitions: int,
    policy_path: Path | None,
    source_environment: Mapping[str, str] | None = None,
    configs: Sequence[str] | None = None,
    replacing_actions: frozenset[str] = score.MANIFEST_REPLACING_ACTIONS,
    split_composite_source_ids: bool = False,
    record_writer: records.RecordWriter | None = None,
    units: unit_cache.UnitCache | None = None,
) -> dict[str, object]:
    """Score layers A, D and R as separate cells next to the Kiji/A4 layer C.

    Layer C stays the top-level `runs`: the generated documents never enter
    those cells, so their numbers are unchanged by this block.
    """
    raw_by_id = {
        document.uid: document
        for document in (
            record.to_document() for record in agentic.generate(agentic.PUBLISHED_PARTITION)
        )
    }
    full_measurements = []
    for layer, documents in (("A", prepared.identifiers), ("R", prepared.repeats)):
        with stages.labels(layer=layer), stages.measure("validator_measurements"):
            full_measurements.append(score.collect_validator_measurements(
                validator_probe,
                [raw_by_id[document.uid] for document in documents],
                (document.uid for document in documents),
            ))
    full_identifier_measurements, full_repeat_measurements = full_measurements
    identifier_measurements = records.filter_measurements(
        full_identifier_measurements, prepared.identifiers
    )
    repeat_measurements = records.filter_measurements(
        full_repeat_measurements, prepared.repeats
    )
    if record_writer is not None:
        record_writer.layer_measurements.update({
            agentic.LAYER_IDENTIFIERS: full_identifier_measurements,
            agentic.LAYER_REPEATS: full_repeat_measurements,
        })
        if not any(layer == "C" for layer in record_writer.document_layers.values()):
            record_writer.measurements = full_identifier_measurements
    layers: dict[str, object] = {
        "schema_version": 1,
        "generator": prepared.manifest,
        "scored_label_contract": score.scored_label_contract_report(
            prepared.contract,
            prepared.identifiers + prepared.lookalikes + prepared.repeats,
        ),
        "C": {
            "description": "Kiji EN/DE holdout plus the A4 negative corpus",
            "source": "runs",
        },
    }
    for layer, description, documents, measurements in (
        (
            agentic.LAYER_IDENTIFIERS,
            "generated identifiers in agentic surfaces, with checksum-invalid twins",
            prepared.identifiers,
            identifier_measurements,
        ),
        (
            agentic.LAYER_LOOKALIKES,
            "generated benign lookalikes; every predicted byte is a false positive",
            prepared.lookalikes,
            None,
        ),
        (
            agentic.LAYER_REPEATS,
            "repeat-value slice: every repeat of a value is gold, colliding "
            "words and digit runs are not",
            prepared.repeats,
            repeat_measurements,
        ),
    ):
        runs, provenance = execute_measurements(
            repo_root=repo_root,
            binary=binary,
            documents=documents,
            davlan_model=davlan_model,
            threshold=threshold,
            diagnostics_dir=diagnostics_dir / f"layer-{layer}",
            warmup_count=warmup_count,
            measured_repetitions=measured_repetitions,
            validator_measurements=measurements,
            source_environment=source_environment,
            policy_path=policy_path,
            configs=configs,
            replacing_actions=replacing_actions,
            split_composite_source_ids=split_composite_source_ids,
            record_writer=record_writer,
            record_layer=layer,
            units=units,
        )
        block: dict[str, object] = {
            "description": description,
            "population": score.population_summary(documents),
            "runs": runs,
            "repetitions": provenance,
        }
        if measurements is not None:
            block["validator_gold_census"] = score.validator_gold_census(
                documents, measurements
            )
        layers[layer] = block
    return layers


def load_scorecard(path: Path, label: str) -> dict[str, object]:
    if not path.is_file():
        raise BaselineError(f"{label} scorecard is missing: {path}")
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise BaselineError(f"cannot read {label} scorecard {path}: {error}") from error
    if not isinstance(value, dict):
        raise BaselineError(f"{label} scorecard must be a JSON object")
    return value


@stages.timed("artifact_write")
def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")
    temporary.replace(path)


def source_tree_identity(repo_root: Path) -> tuple[dict[str, str] | None, str | None]:
    paths = ("crates", "scripts/bench", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml")
    dirty = subprocess.run(
        ["git", "status", "--porcelain", "--untracked-files=all", "--", *paths],
        cwd=repo_root, check=False, capture_output=True, text=True,
    )
    if dirty.returncode != 0:
        return None, "cannot inspect measured source inputs"
    if dirty.stdout.strip():
        return None, "measured source inputs are dirty or untracked"
    try:
        values = subprocess.run(
            ["git", "rev-parse", "HEAD", "HEAD:crates", "HEAD:scripts/bench"],
            cwd=repo_root, check=True, capture_output=True, text=True,
        ).stdout.splitlines()
    except subprocess.CalledProcessError as error:
        return None, f"cannot resolve measured source trees ({error})"
    names = ("revision", "crates_tree_hash", "harness_tree_hash")
    return dict(zip(names, values, strict=True)), None


def observation_cache_dir(repo_root: Path, configured: Path | None) -> Path:
    if configured is not None:
        return repo_path(repo_root, configured)
    try:
        common = subprocess.run(
            ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
            cwd=repo_root, check=True, capture_output=True, text=True,
        ).stdout.strip()
    except subprocess.CalledProcessError:
        return repo_root / "target/bench-data/cache"
    return Path(common).parent / "target/bench-data/cache"


def run_unit_shadow(output_dir: Path, candidate: Mapping[str, object],
                    record_writer: records.RecordWriter, units: unit_cache.UnitCache) -> dict:
    """Write the record assembled from stored units under the live record's header."""
    rows, swapped = record_writer.assembled_rows(
        lambda config, document: units.peek(config, unit_cache.detector_request(document)))
    assembled = output_dir / "observations-assembled.jsonl.gz"
    record_writer.write(assembled, candidate, add_reference=True, rows=rows)
    return {"assembled": assembled, "rows": len(rows), "assembled_from_units": swapped,
            "identity_sha256": units.identity_sha256}


def finish_unit_shadow(output_dir: Path, live: Path, shadow: dict) -> None:
    assembled = shadow.pop("assembled")
    # Equal headers by construction, so the whole files must be equal bytes.
    report = {**shadow, "live_sha256": score.sha256_file(live),
              "assembled_sha256": score.sha256_file(assembled),
              "rows_compared": unit_cache.compare_rows(live, assembled)}
    report["passed"] = (report["live_sha256"] == report["assembled_sha256"]
                        and shadow["assembled_from_units"] == shadow["rows"])
    write_json(output_dir / "unit-shadow.json", report)
    if not report["passed"]:
        raise CandidateError("unit shadow failed: the assembled record differs or misses units")


def store_observations_if_unchanged(cache_dir: Path, key: Mapping[str, object],
                                    record: Path, read_key) -> None:
    if read_key()[0] != key:
        raise CandidateError("effective inputs changed during capture; refusing cache publication")
    benchmark_cache.store_layers(cache_dir, key, record)


@stages.timed("input_inventory")
def observation_cache_key(
    *,
    repo_root: Path,
    args: argparse.Namespace,
    policy_path: Path | None,
    policy_sha256: str | None,
    corpus_sha256: str,
    contract: score.ScoredLabelContract,
    model_provenance: Sequence[Mapping[str, object]],
    policy_dependencies: Mapping[str, object] | None,
    agentic_prepared: agentic.PreparedLayers | None,
    document_ids: Sequence[str],
    threshold: float,
    source_environment: Mapping[str, str],
    binary: Path,
    validator_probe: Path,
    davlan_model: Path,
    layer_specs: Mapping[str, str] | None = None,
) -> tuple[dict[str, object] | None, str | None]:
    """Key a capture on what determines its observation bytes, never on the commit.

    Source revisions, tree hashes and documentation stay out: the built
    executables' bytes, the policy closure, models, runtime and environment, and
    the per-layer sub-specifications (which bind the capture harness) decide
    detection output and record contents.
    """
    source_identity, reason = source_tree_identity(repo_root)
    if source_identity is None:
        return None, reason
    model_shas = {
        str(item["model_id"]): str(item["observed_sha256"])
        for item in model_provenance
    }
    agentic_contract = agentic_prepared.contract.sha256 if agentic_prepared else None
    try:
        files = {"detector_binary": binary, "validator_binary": validator_probe,
                 "dataset": repo_path(repo_root, args.dataset),
                 "negative_corpus": repo_path(repo_root, args.negative_corpus),
                 "benchmark_protocol": repo_root / benchmark_spec.PROTOCOL}
        models = {}
        policy = None
        if policy_path:
            files["policy"] = policy_path
            policy = tomllib.loads(policy_path.read_text(encoding="utf-8"))
            if policy.get("safety_net", {}).get("backend") not in (None, "nym"):
                return None, "external safety-net execution is not reusable"
            # The native policy loader resolves external paths from the working directory.
            for section in ("ner", "dob_judge"):
                config = policy.get(section, {})
                if config.get("model_dir") and (section != "dob_judge" or config.get("enabled") is True):
                    path = Path(config["model_dir"]).expanduser()
                    models[section] = path if path.is_absolute() else repo_root / path
            nym = policy.get("safety_net", {}).get("nym", {})
            if policy.get("safety_net", {}).get("backend") == "nym":
                path = Path(nym["model_dir"]).expanduser()
                models["nym"] = path if path.is_absolute() else repo_root / path
            policy_dependencies = agentic.policy_dependency_provenance(policy_path, repo_root, policy)
            if score.sha256_file(policy_path) != policy_sha256:
                return None, "policy changed after loading"
        else:
            models["davlan"] = davlan_model
        if args.scored_labels:
            files["scored_labels"] = repo_path(repo_root, args.scored_labels)
        if args.agentic_scored_labels:
            files["agentic_scored_labels"] = repo_path(repo_root, args.agentic_scored_labels)
        runtime = capture_identity.native_runtime({"detector": binary, "validator": validator_probe})
        inputs = capture_identity.snapshot(files=files, models=models,
                                          environment=build_no_opf_environment(source_environment), runtime=runtime)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, agentic.LayerError) as error:
        return None, f"effective input inventory is unresolved ({type(error).__name__}: {error})"
    return {
        "schema_version": capture_identity.SCHEMA_VERSION,
        "effective_inputs": inputs,
        "binary_sha256": inputs["files"]["detector_binary"],
        "record_schema_version": records.SCHEMA_VERSION,
        "layer_specs": dict(layer_specs) if layer_specs is not None else None,
        "capture_protocol": benchmark_spec.capture_protocol(args),
        "response_validation": benchmark_spec.response_validation(args),
        "policy_sha256": policy_sha256,
        "policy_path": portable_repo_path(repo_root, policy_path) if policy_path else None,
        "policy_dependencies": policy_dependencies,
        "corpus_sha256": corpus_sha256,
        "seed": args.seed,
        "scored_labels_sha256": contract.sha256 or contract.contract_id,
        "agentic_scored_labels_sha256": agentic_contract,
        "agentic_corpus_sha256": agentic_prepared.manifest["corpus_sha256"] if agentic_prepared else None,
        "layer_spec": copy.deepcopy(agentic_prepared.manifest) if agentic_prepared else None,
        "model_bundle_sha256": model_shas,
        "environment": observation_environment_identity(source_environment),
        "ner_threshold": threshold,
        "profile": args.profile,
        "max_documents": args.quick_documents if args.profile == "quick" else None,
        "release": args.release,
        "build_features": subject_build.required_features(
            ("policy-file",) if policy_path else tuple(score.DEFAULT_CONFIGS)),
        "warmups": args.warmups,
        "measured_repetitions": args.measured_repetitions,
        "hardware": platform.platform() + "; " + platform.processor(),
        "document_ids_sha256": hashlib.sha256(
            json.dumps(list(document_ids), separators=(",", ":")).encode("utf-8")
        ).hexdigest(),
    }, None


def diagnostics(scorecard: Mapping[str, object]) -> dict[str, object]:
    runs = scorecard.get("runs")
    if not isinstance(runs, list) or not runs:
        raise CandidateError("candidate scorecard has no diagnostic runs")
    return {
        "schema_version": score.SCORECARD_SCHEMA_VERSION,
        "runs": [
            {
                "config": run["config"],
                "scored_population": run["scored_population"],
                "failed_closed_population": run["failed_closed_population"],
                "per_language": run["per_language"],
                "per_label": run["per_label_recall"],
                **(
                    {
                        "validator_recall_by_label": run[
                            "validator_recall_by_label"
                        ]
                    }
                    if "validator_recall_by_label" in run
                    else {}
                ),
                "per_negative_category": run["per_negative_category"],
                "pipeline_availability": run["pipeline_availability"],
                "pipeline_contract": run["pipeline_contract"],
            }
            for run in runs
        ],
    }


def _contract_label(scorecard: Mapping[str, object]) -> str:
    contract_id, version, _ = score.scorecard_scored_label_contract_identity(scorecard)
    block = scorecard.get("scoring", {}).get("scored_label_contract")
    excluded = block.get("excluded_labels", []) if isinstance(block, dict) else []
    suffix = f" (excludes {', '.join(excluded)})" if excluded else ""
    return f"{contract_id} v{version}{suffix}"


def markdown_summary(
    scorecard: Mapping[str, object],
    regression: Mapping[str, object],
    readiness: Mapping[str, object],
    performance: Mapping[str, object],
) -> str:
    lines = [
        "# Gaze canonical no-OPF benchmark",
        "",
        f"- Scored-label contract: **{_contract_label(scorecard)}**",
        f"- Regression: **{regression['status']}**",
        f"- Release readiness: **{readiness['status']}**",
        f"- Performance: **{performance['disposition']} / {performance['status']}**",
        "",
        "| Config | Attempted | Failed closed | Leaked bytes | Restore failures "
        "| Strict rejections | Residual suspects | clean_ms p95 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for run in scorecard["runs"]:
        counts = score._run_correctness_counts(run)
        clean_p95 = run["latency_ms"].get("clean_ms", {}).get("p95")
        clean_display = f"{float(clean_p95):.3f}" if clean_p95 is not None else "n/a"
        lines.append(
            f"| {run['config']} | {counts['attempted_documents']} | "
            f"{counts['failed_closed_documents']} | "
            f"{counts['leaked_labeled_utf8_bytes']} | "
            f"{counts['restore_failures']} | {counts['strict_rejections']} | "
            f"{counts['residual_suspects']} | "
            f"{clean_display} |"
        )
    lines.extend(
        [
            "",
            "## Validator-backed versus shape-only recall",
            "",
            "Gold that fails its own validator stays scored. The last two columns "
            "split the headline leaked bytes of this arm by that verdict; they "
            "add up to the label's leaked bytes and never replace them.",
            "",
            "| Config | Label | Applicable validator(s) | Gold pass | Gold fail "
            "| Validator-backed full-coverage recall | Shape-only full-coverage recall "
            "| Leaked bytes, validator-passed gold | Leaked bytes, validator-failed gold |",
            "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        ]
    )
    for run in scorecard["runs"]:
        for label, block in run["validator_recall_by_label"].items():
            if block["applicability"] == "applicable":
                validators = ", ".join(block["validator_kinds"])
                passed = str(block["validator_passed_gold_spans"])
                failed = str(block["validator_failed_gold_spans"])
                validator_recall = (
                    f"{block['validator_backed_recall']['full_coverage_recall']:.6f}"
                )
                shape_recall = (
                    f"{block['shape_only_recall']['full_coverage_recall']:.6f}"
                )
                split = block["production_recall_by_gold_validity"]
                passed_leak = str(split["validator_passed_gold"]["leaked_utf8_bytes"])
                failed_leak = str(split["validator_failed_gold"]["leaked_utf8_bytes"])
            else:
                validators = block["applicability"]
                passed = "n/a"
                failed = "n/a"
                validator_recall = "n/a"
                shape_recall = "n/a"
                passed_leak = "n/a"
                failed_leak = "n/a"
            lines.append(
                f"| {run['config']} | {label} | {validators} | {passed} | "
                f"{failed} | {validator_recall} | {shape_recall} | "
                f"{passed_leak} | {failed_leak} |"
            )
    if isinstance(scorecard.get("layers"), dict):
        lines.extend(_layers_summary(scorecard))
    return "\n".join(lines) + "\n"


def _layers_summary(scorecard: Mapping[str, object]) -> list[str]:
    layers = scorecard["layers"]
    generator = layers["generator"]
    lines = [
        "",
        "## Agentic layers",
        "",
        f"Generator v{generator['generator_version']}, partition "
        f"`{generator['partition']}`, corpus sha256 `{generator['corpus_sha256']}`. "
        "Layer C is the table above.",
        "",
        "| Layer | Config | Documents | Failed closed | Gold bytes | Leaked bytes "
        "| False-positive bytes |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for layer in (agentic.LAYER_IDENTIFIERS, agentic.LAYER_LOOKALIKES, agentic.LAYER_REPEATS):
        for run in layers[layer]["runs"]:
            utf8 = run["metrics"]["utf8_bytes"]
            availability = run["pipeline_availability"]
            lines.append(
                f"| {layer} | {run['config']} | {availability['attempted_documents']} | "
                f"{availability['failed_closed_documents']} | {utf8['pii']} | "
                f"{utf8['leaked']} | {utf8['false_positive']} |"
            )
    lines.extend(["", agentic.coverage_grid(scorecard).rstrip("\n")])
    return lines


def _status_document(kind: str, result: Mapping[str, object]) -> dict[str, object]:
    passed = bool(result["passed"])
    return {
        "schema_version": 1,
        "kind": kind,
        "status": "passed" if passed else "failed",
        "passed": passed,
        "failures": copy.deepcopy(result.get("failures", [])),
    }


def accept_baseline(
    args: argparse.Namespace,
    candidate: Mapping[str, object],
    regression: Mapping[str, object],
    readiness: Mapping[str, object],
) -> None:
    if args.accept_baseline is None:
        if args.accept_baseline_confirm is not None:
            raise BaselineAcceptanceError(
                "--accept-baseline-confirm requires --accept-baseline"
            )
        return
    if args.profile != "full":
        raise BaselineAcceptanceError(
            "only a full-profile result may become a baseline"
        )
    if args.accept_baseline_confirm != BASELINE_CONFIRMATION:
        raise BaselineAcceptanceError(
            "baseline acceptance requires --accept-baseline-confirm "
            f"{BASELINE_CONFIRMATION}"
        )
    initializing = args.compare_baseline is None
    if initializing and args.accept_baseline.exists():
        raise BaselineAcceptanceError(
            "refusing to overwrite an existing baseline without --compare-baseline"
        )
    if not initializing and (
        args.compare_baseline.resolve() != args.accept_baseline.resolve()
    ):
        raise BaselineAcceptanceError(
            "--compare-baseline and --accept-baseline must name the same reviewed file"
        )
    regression_failed = not initializing and regression.get("passed") is not True
    if regression_failed or readiness.get("passed") is not True:
        raise BaselineAcceptanceError(
            "refusing to accept a regressing or not-release-ready candidate"
        )
    write_json(args.accept_baseline, candidate)


def validate_cli_guards(args: argparse.Namespace) -> None:
    if args.performance_gating and args.compare_baseline is None:
        raise BaselineError("--performance-gating requires --compare-baseline")
    if args.accept_baseline is None:
        if args.accept_baseline_confirm is not None:
            raise BaselineAcceptanceError(
                "--accept-baseline-confirm requires --accept-baseline"
            )
        return
    if args.profile != "full":
        raise BaselineAcceptanceError(
            "only a full-profile result may become a baseline"
        )
    if args.accept_baseline_confirm != BASELINE_CONFIRMATION:
        raise BaselineAcceptanceError(
            "baseline acceptance requires --accept-baseline-confirm "
            f"{BASELINE_CONFIRMATION}"
        )
    if args.compare_baseline is None and args.accept_baseline.exists():
        raise BaselineAcceptanceError(
            "refusing to overwrite an existing baseline without --compare-baseline"
        )
    if args.compare_baseline is not None and (
        args.compare_baseline.resolve() != args.accept_baseline.resolve()
    ):
        raise BaselineAcceptanceError(
            "--compare-baseline and --accept-baseline must name the same reviewed file"
        )


def policy_ner_settings(
    policy_data: dict[str, Any],
    policy_path: Path,
    default_model: Path,
    default_threshold: float,
) -> tuple[Path, float]:
    if "ner" not in policy_data:
        return default_model, default_threshold
    try:
        ner = policy_data["ner"]
        model_path = Path(ner["model_dir"]).expanduser()
        model = (
            model_path if model_path.is_absolute() else policy_path.parent / model_path
        ).resolve()
        threshold = float(ner["threshold"])
    except (KeyError, TypeError, ValueError) as error:
        raise CandidateError(f"policy NER settings are invalid: {error}") from error
    return model, threshold


def policy_ner_provenance(
    repo_root: Path, model: Path, threshold: float, policy_data: dict[str, Any] | None
) -> tuple[float | None, list[dict[str, object]]]:
    if policy_data is not None and "ner" not in policy_data:
        return None, []
    return threshold, validate_required_models(repo_root, model)


def finish_run(
    args: argparse.Namespace,
    output_dir: Path,
    candidate: dict[str, object],
) -> int:
    readiness_result = score.evaluate_release_readiness(
        candidate,
        expected_configs=("policy-file",) if args.policy else score.DEFAULT_CONFIGS,
        production_config="policy-file" if args.policy else score.PRODUCTION_CONFIG,
    )
    readiness_correctness_failed = not readiness_result["passed"]
    if args.profile != "full":
        readiness_result = copy.deepcopy(readiness_result)
        readiness_result["passed"] = False
        readiness_result["failures"].append(
            {
                "gate": "full_profile_required",
                "reason": "a sampled quick run cannot establish release readiness",
            }
        )
    readiness = _status_document("release_readiness", readiness_result)
    if args.compare_baseline is None:
        regression: dict[str, object] = {
            "schema_version": 1,
            "kind": "regression",
            "status": "not_compared",
            "passed": None,
            "failures": [],
        }
        performance: dict[str, object] = {
            "schema_version": 1,
            "kind": "performance",
            "status": "not_compared",
            "passed": None,
            "gating": args.performance_gating,
            "disposition": "gating" if args.performance_gating else "informational",
            "tolerance_percent": args.performance_tolerance_percent,
            "comparisons": [],
            "failures": [],
        }
    else:
        baseline = load_scorecard(args.compare_baseline, "baseline")
        comparison = score.compare_scorecards(candidate, baseline)
        regression = _status_document("regression", comparison["regression"])
        performance_result = score.compare_performance(
            candidate,
            baseline,
            tolerance_percent=args.performance_tolerance_percent,
            gating=args.performance_gating,
        )
        performance = {
            "schema_version": 1,
            "kind": "performance",
            "status": "passed" if performance_result["passed"] else "failed",
            **performance_result,
        }

    write_json(output_dir / "scorecard-v4.json", candidate)
    write_json(output_dir / "diagnostics.json", diagnostics(candidate))
    write_json(output_dir / "regression-status.json", regression)
    write_json(output_dir / "release-readiness-status.json", readiness)
    write_json(output_dir / "performance-status.json", performance)
    (output_dir / "summary.md").write_text(
        markdown_summary(candidate, regression, readiness, performance),
        encoding="utf-8",
    )

    accept_baseline(args, candidate, regression, readiness)
    if regression["passed"] is False:
        return 3
    if args.profile == "full" and readiness["passed"] is False:
        return 4
    if args.profile == "quick" and readiness_correctness_failed:
        return 4
    if args.performance_gating and performance["passed"] is False:
        return 5
    return 0


def run(args: argparse.Namespace) -> int:
    root = Path(__file__).resolve().parents[2]
    output = repo_path(root, args.output_dir) / args.profile / "run-evidence.json"
    with stages.session(output, scorecard=output.parent / "scorecard-v4.json",
                        record=output.parent / "observations-v1.jsonl.gz"):
        return _run(args)


def _run(args: argparse.Namespace) -> int:
    benchmark_spec.require_runtime()
    repo_root = Path(__file__).resolve().parents[2]
    source_environment = dict(os.environ)
    if args.compare_baseline is not None:
        args.compare_baseline = repo_path(repo_root, args.compare_baseline)
    if args.accept_baseline is not None:
        args.accept_baseline = repo_path(repo_root, args.accept_baseline)
    validate_cli_guards(args)
    output_dir = repo_path(repo_root, args.output_dir) / args.profile
    dataset_path = repo_path(repo_root, args.dataset)
    negative_path = repo_path(repo_root, args.negative_corpus)
    davlan_model = args.model_dir.expanduser().resolve()
    policy_path = repo_path(repo_root, args.policy).resolve() if args.policy else None
    policy_sha = None
    policy_data = None
    nym_bundle_sha = None
    nym_expected_sha = None
    gliner_bundle_provenance = None
    effective_threshold = args.threshold
    if policy_path is not None:
        if not policy_path.is_file():
            raise CandidateError(f"policy is missing: {policy_path}")
        policy_sha = score.sha256_file(policy_path)
        try:
            policy_data = tomllib.loads(policy_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, tomllib.TOMLDecodeError) as error:
            raise CandidateError(f"cannot read policy {policy_path}: {error}") from error
        davlan_model, effective_threshold = policy_ner_settings(
            policy_data, policy_path, davlan_model, effective_threshold
        )
        if policy_data.get("safety_net", {}).get("backend") == "nym":
            try:
                nym_path = Path(
                    policy_data["safety_net"]["nym"]["model_dir"]
                ).expanduser()
            except (KeyError, TypeError) as error:
                raise CandidateError(f"policy Nym model_dir is missing or invalid: {error}") from error
            nym_dir = (
                nym_path if nym_path.is_absolute() else policy_path.parent / nym_path
            ).resolve()
            nym_manifest = nym_dir / "SHA256SUMS"
            if not nym_manifest.is_file():
                raise ModelBundleError(f"Nym checksum manifest is missing: {nym_manifest}")
            nym_bundle_sha = score.sha256_file(nym_manifest)
            artifacts_source = (
                repo_root / "crates/gaze-recognizers/src/safety_net/nym/artifacts.rs"
            ).read_text(encoding="utf-8")
            pin = re.search(
                r'NYM_SMALL_INT8_BUNDLE_SHA256: &str =\s*"([0-9a-f]{64})"',
                artifacts_source,
            )
            if pin is None:
                raise ModelBundleError("Nym bundle pin is missing from recognizer source")
            nym_expected_sha = pin.group(1)
            if nym_bundle_sha != nym_expected_sha:
                raise ModelBundleError(
                    f"Nym bundle digest mismatch: expected {nym_expected_sha}, got {nym_bundle_sha}"
                )
        gliner_bundle_provenance = validate_gliner_dob_bundle(
            repo_root, policy_path, policy_data
        )
    scored_label_contract = load_scored_label_contract(repo_root, args.scored_labels)
    if stages.CURRENT.get() is not None:
        stages.LABELS.set({"contract": getattr(scored_label_contract, "contract_id", "unavailable")})
    try:
        agentic_prepared = (
            None
            if args.no_agentic_layers
            else agentic.prepare(repo_root, args.agentic_scored_labels)
        )
    except agentic.LayerError as error:
        raise CandidateError(f"agentic layers: {error}") from error

    recorded_threshold, model_provenance = policy_ner_provenance(
        repo_root, davlan_model, effective_threshold, policy_data
    )
    if nym_bundle_sha is not None:
        model_provenance.append(
            {
                "model_id": "nym-small-int8",
                "digest_kind": "SHA256SUMS",
                "expected_sha256": nym_expected_sha,
                "observed_sha256": nym_bundle_sha,
            }
        )
    policy_dependencies = None
    if policy_data is not None:
        try:
            policy_dependencies = agentic.policy_dependency_provenance(
                policy_path, repo_root, policy_data
            )
        except agentic.LayerError as error:
            raise CandidateError(f"policy dependencies: {error}") from error
    if gliner_bundle_provenance is not None:
        model_provenance.append(gliner_bundle_provenance)
    if dataset_path.is_file():
        dataiku.verify_dataset(dataset_path)
    elif args.no_download:
        raise CandidateError(f"Dataiku dataset is missing: {dataset_path}")
    else:
        dataiku.fetch_dataset(dataset_path)
    loaded_input_hashes = {"dataset": score.sha256_file(dataset_path),
                           "negative": score.sha256_file(negative_path)}
    positive_documents, dataiku_report = dataiku.load_documents(dataset_path)
    negative_documents, negative_report = load_negative_documents(negative_path)
    available_documents = positive_documents + negative_documents
    original_available_documents = available_documents
    max_documents = args.quick_documents if args.profile == "quick" else None
    if max_documents is not None and max_documents <= 0:
        raise CandidateError("quick document count must be positive")
    documents, sampling_report = score.stratified_sample(
        available_documents, max_documents, seed=args.seed
    )
    if args.profile == "full" and len(documents) != len(available_documents):
        raise CandidateError("full profile did not select the complete corpus")
    # Applied after sampling: the sample is keyed by document identity only, so
    # a contract changes which gold is scored, never which documents run.
    try:
        available_documents = score.apply_scored_label_contract(
            available_documents, scored_label_contract
        )
        documents = score.apply_scored_label_contract(documents, scored_label_contract)
    except score.ScoredLabelContractError as error:
        raise CandidateError(str(error)) from error

    metadata, dataset_report = composite_dataset_report(dataiku_report, negative_report)
    spec = benchmark_spec.resolve(
        repo_root, corpus_sha256=dataset_report["integrity"]["sha256"], seed=args.seed,
        available=original_available_documents, prepared=agentic_prepared,
        profile=args.profile, warmups=args.warmups, repetitions=args.measured_repetitions,
    )
    profile = "release" if args.release else "debug"
    with stages.measure("build", role="detector", executed=not args.skip_build):
        if args.skip_build:
            binary = (Path(os.environ.get("CARGO_TARGET_DIR", str(repo_root / "target")))
                      / profile / "examples/clean_for_bench")
            build_receipt = subject_build.unqualified("skip_build")
        else:
            binary, build_receipt = subject_build.build(
                repo_root, ("policy-file",) if policy_path else tuple(score.DEFAULT_CONFIGS),
                release=args.release, builder=subject_build.cargo_build_binary)
    if not binary.is_file():
        raise CandidateError(f"benchmark binary is missing: {binary}")
    validator_probe = (
        validator_probe_binary(repo_root, release=args.release)
        if args.skip_build
        else build_validator_probe(repo_root, release=args.release)
    )
    if not validator_probe.is_file():
        raise CandidateError(f"validator recall probe is missing: {validator_probe}")
    cache_dir = observation_cache_dir(repo_root, args.cache_dir)
    cache_key = None
    evidence = stages.CURRENT.get()

    def read_key():
        return observation_cache_key(
            repo_root=repo_root, args=args, policy_path=policy_path, policy_sha256=policy_sha,
            corpus_sha256=dataset_report["integrity"]["sha256"], contract=scored_label_contract,
            model_provenance=model_provenance, policy_dependencies=policy_dependencies,
            agentic_prepared=agentic_prepared, document_ids=[document.uid for document in documents],
            threshold=effective_threshold, source_environment=source_environment,
            binary=binary, validator_probe=validator_probe, davlan_model=davlan_model,
            layer_specs=benchmark_spec.layer_specs(spec),
        )

    bypass = ("independent_cross_check" if benchmark_spec.capture_protocol(args)["mode"] == "cross-check"
              else "live_capture_required" if args.no_unit_reuse or args.measured_repetitions != 1
              else "fresh_performance_required" if args.performance_gating
              else "unbound_skip_build" if args.skip_build
              else "unqualified_subject_build" if build_receipt["mode"] != "producer-build"
              else "explicit_no_cache" if args.no_cache else None)
    if bypass is None:
        cache_key, bypass = read_key()
    if cache_key is None:
        # Never silent: a disabled cache turns a reusable gate into a full capture.
        requested = bypass in ("explicit_no_cache", "fresh_performance_required", "unbound_skip_build",
                               "independent_cross_check", "live_capture_required")
        print(f"{'observation cache bypassed' if requested else 'WARNING observation cache DISABLED'}: "
              f"{bypass}; every document is captured live", file=sys.stderr)
    if evidence is not None:
        evidence.cache = {"status": "disabled" if cache_key is None else "miss",
                          "key_sha256": benchmark_cache.key_digest(cache_key) if cache_key else None,
                          "reason": bypass}
    output_record = output_dir / "observations-v1.jsonl.gz"
    if cache_key is not None:
        if loaded_input_hashes != {"dataset": score.sha256_file(dataset_path),
                                   "negative": score.sha256_file(negative_path)}:
            raise CandidateError("corpus inputs changed after loading")
        cache_status = benchmark_cache.restore_layers(cache_dir, cache_key, output_record)
        if evidence is not None:
            evidence.cache.update(status="hit" if cache_status == "hit" else "miss", reason=cache_status)
        print(f"observation cache: {cache_status}")
        if cache_status == "hit":
            try:
                # The executable was rebuilt from this checkout and hashes equal,
                # so the replay binds this specification and producer build.
                records.rebind_reuse(output_record, spec, build_receipt["binary_sha256"],
                                     {"gaze": build_receipt["source"], "subject_build": build_receipt})
                candidate = records.rescore(
                    output_record, scored_label_contract,
                    agentic_prepared.contract if agentic_prepared else None,
                    max_workers=args.score_jobs,
                )
                benchmark_spec.require_same(candidate, {"benchmark_spec": spec})
                subject_build.validate(candidate, score.sha256_file(binary))
                if read_key()[0] != cache_key:
                    raise records.RecordError("effective inputs changed during cache verification")
            except (records.RecordError, OSError, ValueError):
                if evidence is not None:
                    evidence.cache.update(status="miss", reason="miss_replay")
                output_record.unlink(missing_ok=True)
            else:
                return finish_run(args, output_dir, candidate)

    units = unit_key = None
    # Per-document reuse needs the same verified inventory; --no-cache reads and
    # writes no unit, except that a shadow looks units up to assemble its copy.
    # Timing captures stay fully live.
    if cache_key is not None or (args.unit_shadow and bypass == "explicit_no_cache"):
        unit_key = cache_key if cache_key is not None else read_key()[0]
        if unit_key is not None:
            units = unit_cache.UnitCache(
                cache_dir, unit_cache.detection_identity(
                    unit_key, repo_root / "scripts/bench", capture_identity.machine_identity()),
                read=not args.no_cache, write=not args.no_cache)
    if args.unit_shadow and units is None:
        raise CandidateError("unit shadow needs a verified effective input inventory")
    with stages.labels(layer="C"), stages.measure("validator_measurements"):
        complete_validator_measurements = score.collect_validator_measurements(
            validator_probe,
            original_available_documents,
            (document.uid for document in documents),
        )
    validator_measurements = records.filter_measurements(
        complete_validator_measurements, available_documents
    )
    extra_documents = (
        [record.to_document() for record in agentic.generate(agentic.PUBLISHED_PARTITION)]
        if agentic_prepared is not None else []
    )
    record_writer = records.RecordWriter(
        original_available_documents, complete_validator_measurements,
        corpus_sha256=dataset_report["integrity"]["sha256"], binary=binary,
        extra_documents=extra_documents,
        capture_protocol=benchmark_spec.capture_protocol(args),
        response_validation=benchmark_spec.response_validation(args),
        layer_contract=agentic_prepared.contract if agentic_prepared is not None else None,
    )
    if unit_key is not None and record_writer.binary_sha256 != unit_key["binary_sha256"]:
        raise CandidateError("executable changed after cache input inventory")
    runs, repetition_provenance = execute_measurements(
        repo_root=repo_root,
        binary=binary,
        documents=documents,
        davlan_model=davlan_model,
        threshold=effective_threshold,
        diagnostics_dir=output_dir / "logs",
        warmup_count=args.warmups,
        measured_repetitions=args.measured_repetitions,
        validator_measurements=validator_measurements,
        policy_path=policy_path,
        source_environment=source_environment,
        record_writer=record_writer,
        units=units,
    )
    dataset_report["validator_gold_census"] = score.validator_gold_census(
        available_documents, validator_measurements
    )
    candidate = score.assemble_scorecard(
        repo_root=repo_root,
        dataset_metadata=metadata,
        dataset_report=dataset_report,
        sampling_report=sampling_report,
        parameters={
            "profile": args.profile,
            "configs": ["policy-file"] if policy_path else list(score.DEFAULT_CONFIGS),
            "policy_sha256": policy_sha,
            "binary_profile": profile,
            "max_documents": max_documents,
            "sampling_seed": args.seed,
            "ner_threshold": recorded_threshold,
            "warmup_count": args.warmups,
            "measured_repetitions": args.measured_repetitions,
            "opf": False,
        },
        runs=runs,
        scored_label_contract=score.scored_label_contract_report(
            scored_label_contract, documents
        ),
    )
    candidate["runner_provenance"] = {
        "entry_point": "scripts/bench/run_no_opf_benchmark.py",
        "profile": args.profile,
        "model_bundles": model_provenance,
        "policy_dependencies": policy_dependencies,
        "policy": {"path": portable_repo_path(repo_root, policy_path), "sha256": policy_sha}
        if policy_path else None,
        "hardware": platform.platform() + "; " + platform.processor(),
        "machine": capture_identity.machine_identity(),
        "warmup_count": args.warmups,
        "measured_repetitions": args.measured_repetitions,
        "repetitions": repetition_provenance,
        "latency_source": "validated response timing.clean_ms",
        "cold_start_metric": "external process start to first validated response",
        "validator_recall_probe": {
            "protocol_schema_version": validator_measurements["schema_version"],
            "manifest": score.VALIDATOR_PROBE_MANIFEST.as_posix(),
            "validator_recognizers": validator_measurements["validator_recognizers"],
        },
    }

    if agentic_prepared is not None:
        with stages.labels(contract=agentic_prepared.contract.contract_id):
            candidate["layers"] = measure_agentic_layers(
                prepared=agentic_prepared,
                repo_root=repo_root,
                binary=binary,
                validator_probe=validator_probe,
                davlan_model=davlan_model,
                threshold=effective_threshold,
                diagnostics_dir=output_dir / "logs",
                warmup_count=args.warmups,
                measured_repetitions=args.measured_repetitions,
                policy_path=policy_path,
                source_environment=source_environment,
                record_writer=record_writer,
                units=units,
            )
        candidate["layers"]["gold_validity"] = {
            "C": agentic.gold_validity_digest(documents, validator_measurements)
        }

    candidate["subject_build"] = build_receipt
    candidate["capture_protocol"] = benchmark_spec.capture_protocol(args)
    candidate["response_validation"] = benchmark_spec.response_validation(args)
    candidate["benchmark_spec"] = spec
    candidate["cache_replay"] = False
    if cache_key is not None:
        candidate["capture_cache"] = benchmark_cache.provenance(cache_key)
    if units is not None:
        candidate["unit_reuse"] = units.provenance()
    output_record = output_dir / "observations-v1.jsonl.gz"
    if args.unit_shadow:
        shadow = run_unit_shadow(output_dir, candidate, record_writer, units)
    candidate["observation_record"] = record_writer.write(
        output_record, candidate, add_reference=True
    )
    if args.unit_shadow:
        current, _ = read_key()
        if (current != unit_key or current["binary_sha256"] != build_receipt["binary_sha256"]
                or unit_cache.detection_identity(current, repo_root / "scripts/bench",
                                                 capture_identity.machine_identity()) != units.identity):
            raise CandidateError("effective inputs or producer executable changed during unit shadow")
        subject_build.validate(candidate, record_writer.binary_sha256)
        finish_unit_shadow(output_dir, output_record, shadow)
    if units is not None and units.write:
        if read_key()[0] != (cache_key if cache_key is not None else unit_key):
            raise CandidateError("effective inputs changed during capture; refusing unit publication")
        published = units.publish()
        if evidence is not None:
            evidence.cache["units"] = {**units.provenance(), "published": published}
    if not args.no_cache and cache_key is not None:
        store_observations_if_unchanged(cache_dir, cache_key, output_record, read_key)
    return finish_run(args, output_dir, candidate)


def main(argv: Sequence[str] | None = None) -> int:
    try:
        return run(parse_args(argv))
    except benchmark_spec.SpecError as error:
        print(f"ERROR [{error.code}]", file=sys.stderr)
        return 2
    except RunnerError as error:
        print(f"ERROR [{error.code}]: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
