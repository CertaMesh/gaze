"""Refusal timings must not suppress an identity verdict."""
import json
import sys
from types import SimpleNamespace

import pytest

import check_detection_identity as checker


@pytest.mark.parametrize("left_ms,right_ms,different", [({}, {}, False), ({}, {"clean_ms": 1}, True),
                                                      ({"clean_ms": 1}, {}, True)])
def test_refused_documents_count_for_identity_not_paired_latency(
    tmp_path, monkeypatch, capsys, left_ms, right_ms, different,
):
    docs = [SimpleNamespace(uid=uid, locale_chain=["en"], text="fixture") for uid in ("ok", "refused")]
    monkeypatch.setattr(checker.dataiku, "verify_dataset", lambda path: None)
    monkeypatch.setattr(checker.dataiku, "load_documents", lambda path: (docs, {}))
    monkeypatch.setattr(checker.runner, "load_negative_documents", lambda path: ([], {}))
    for side, timing in [("base", left_ms), ("candidate", right_ms)]:
        binary = tmp_path / side
        refused = {"pipeline_error_code": "refused", "timing": timing,
                   "audit_rows": ["changed" if different and side == "candidate" else "original"]}
        binary.write_text(f"#!/bin/sh\n# {side}\nread -r request\n"
                          "echo '{\"audit_rows\":[],\"timing\":{\"clean_ms\":2}}'\nread -r request\n"
                          f"echo '{json.dumps(refused)}'\n")
        binary.chmod(0o700)
    monkeypatch.setattr(sys, "argv", ["checker", "--base", str(tmp_path / "base"),
                                      "--candidate", str(tmp_path / "candidate")])
    assert checker.main() == int(different)
    result = json.loads(capsys.readouterr().out)
    assert result["documents"] == 2 and result["pipeline_errors"] == 1
    assert result["latency"]["documents"] == 1
    assert result["mismatches"] == ([{"id": "refused", "fields": ["audit_rows"]}] if different else [])
