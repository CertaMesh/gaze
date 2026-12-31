#!/usr/bin/env python3
"""Measure PDF and image output of the document adapter through the CLI and MCP paths.

The PDFs are synthetic and built here, without a model or network. Layers A, D
and R reuse the committed agentic records: the first record of every cell whose
text a standard PDF font can show line by line. The pages layer adds letters
and invoices with ordinary prose, several pages, scanned pages and literal
token spellings. Selection reads only the text shape, never detector output.
Every one-page text PDF is also drawn as a PNG, which the adapter reads by OCR.

`build` compiles both producers of one checkout, `capture` records one side,
and `gate` scores one input type of two sides with the decision code of the rule
gate. The other input type must not change. A capture also cleans and restores
text, JSON and daemon input, whose results must not change either.
"""
from __future__ import annotations

import argparse
from collections import Counter
import ctypes
from dataclasses import dataclass, replace
import hashlib
import itertools
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

import agentic_layers as agentic
import capture_identity
import gaze_bench_score as score

ROOT = Path(__file__).resolve().parents[2]
HOST = Path(__file__).with_name("native-document-mcp") / "main.rs"
IMAGE = ROOT / "crates/gaze-document/testdata/synthetic_image.png"
CORPUS_SHA256 = "6ebd9fc306286bd95f1a64100dc87c94252fda4b4c67f1033e52baa96a3f41e3"
PATHS = ("cli", "mcp")
RESIDUAL = "custom:document_text"
# `agentic_layers.decide` takes exactly the gate's layer names. The pages layer
# is this corpus's prose layer, so it takes the place of the prose layer C.
PAGES = "C"
LAYER_NAMES = {PAGES: "pages", "A": "A", "D": "D", "R": "R"}
SURFACES = ("pdf", "png")
MAX_LINE = 90
# Pictures are drawn at a usual scan resolution, down to just below the last line.
PIXELS_PER_POINT = 200 / 72
PAGE_WIDTH, PAGE_HEIGHT, LINE_HEIGHT, MARGIN = 612, 792, 16, 52
# A missing or broken backend is a broken capture, not a refusal by Gaze.
BACKEND_ERROR = re.compile("pdfium|tesseract|backend|rasteriz", re.IGNORECASE)
CONTROL_POLICY = """schema_version = "0.1.0"
[session]
scope = "conversation"
[policy.rulepacks]
bundled = ["core"]
[[rule]]
kind = "default"
action = "tokenize"
"""
CONTROL_STEP = 1000
# Spacing that gaze-document closes to repair scanned email addresses, in every PDF.
EMAIL_REPAIR = re.compile(r"\S +@ *\S|\S@ +\S|\S@\S+\. +\S")
SESSION_FILE = r'\{"session_blob":"[A-Za-z0-9+/]+={0,2}"\}\n'
SCAN = (("Bill to: ", "Jane Doe"), ("Email: ", "jane.doe@example.invalid"), ("Phone: ", "+1-555-0142"))
SCAN_GOLD = (
    "Bill to: [[GIVENNAME|Jane]] [[SURNAME|Doe]]",
    "Email: [[EMAIL|jane.doe@example.invalid]]",
    "Phone: [[TELEPHONENUM|+1-555-0142]]",
)


@dataclass(frozen=True)
class Scan:
    """A page or image without selectable text: these lines of the committed image."""
    lines: tuple[int, ...]


@dataclass(frozen=True)
class Case:
    document: score.Document
    # One entry per PDF page: selectable text, or a scan.
    pages: tuple[str | Scan, ...]
    # The file type the adapter reads: "pdf", or "png" for a picture of the only page.
    surface: str = "pdf"


def _markup(text):
    """Split `[[LABEL|value]]` markup into the text and its gold spans."""
    out, gold = "", []
    for index, part in enumerate(re.split(r"\[\[([A-Z]+\|[^\]]+)\]\]", text)):
        if index % 2:
            label, part = part.split("|", 1)
            start = len(out.encode())
            gold.append(score.Span(start, start + len(part.encode()), label))
        out += part
    return out, tuple(gold)


NAME = "[[GIVENNAME|Mara]] [[SURNAME|Lindqvist]]"
PAGE_CASES: tuple[tuple[str, tuple[str | Scan, ...]], ...] = (
    ("letter", (
        f"Dear {NAME},\n"
        "thank you for your visit last week. We enclose the signed lease for the flat at\n"
        "[[BUILDINGNUM|14]] [[STREET|Drusk Street]], [[CITY|Kalvik]].\n"
        "Please return one copy within ten days. The heating will be serviced in spring.\n"
        "You can reach us at [[EMAIL|office.lindqvist@example.invalid]] on weekdays.\n"
        "Kind regards\n"
        "Dr. [[SURNAME|Schmidt]]",
    )),
    ("invoice", (
        "Invoice\n"
        f"Bill to: {NAME}\n"
        "Email: [[EMAIL|mara.lindqvist@example.invalid]]\n"
        "Phone: [[TELEPHONENUM|+44-7700-900123]]\n"
        "Description Quantity Price\n"
        "Office chair 2 240.00\n"
        "Delivery 1 15.00\n"
        "Total due 255.00\n"
        "Payment is due within thirty days of receipt.",
    )),
    ("letter_de", (
        "Sehr geehrte Frau [[SURNAME|Lindqvist]],\n"
        "die Prüfung Ihrer Unterlagen ist abgeschlossen. Größere Änderungen sind nicht nötig.\n"
        "Bitte bringen Sie zum nächsten Termin den ausgefüllten Fragebogen mit.\n"
        "Mit freundlichen Grüßen\n"
        "Dr. [[SURNAME|Schmidt]]",
    )),
    ("report_two_pages", (
        f"Visit report\nPatient: {NAME}\nThe patient walked without help and reported no pain.",
        f"Page two\n[[SURNAME|Lindqvist]] will return in May.\nContact: [[EMAIL|mara.lindqvist@example.invalid]]",
    )),
    ("repeat_across_pages", (
        f"Bill to: {NAME}\nThe order was packed on Monday.",
        f"Ship to: {NAME}\nThe order left the warehouse on Tuesday.",
        f"Signed by {NAME}",
    )),
    ("text_then_scan", (f"Cover sheet for {NAME}\nThe scanned form follows.", Scan((0, 1, 2)))),
    ("scan_then_text", (Scan((0, 1, 2)), "Notes\nThe form above was received by [[GIVENNAME|Tomas]] at the front desk.")),
    ("text_scan_text", ("Attachment one", Scan((1, 2)), "End of attachment one")),
    ("scan_only", (Scan((0, 1, 2)),)),
    ("adjacent_values", (
        "[[EMAIL|a.berg@example.invalid]] [[EMAIL|b.berg@example.invalid]]\n"
        "[[EMAIL|a.berg@example.invalid]],[[TELEPHONENUM|+44-7700-900456]]",
    )),
    ("value_only", ("[[EMAIL|a.berg@example.invalid]]",)),
    ("literal_bare_token", (f"The export column Email_1 holds the address of {NAME}.\nscan_1 and Name_2 are column names.",)),
    ("literal_prefixed_token", ("The manual shows <deadbeef:Email_1> as a sample.\nWrite to [[EMAIL|a.berg@example.invalid]].",)),
    ("literal_markup", ("---\n# Heading\n[link](page) & <b>bold</b> \\ ( ) %\nOwner: [[EMAIL|a.berg@example.invalid]]",)),
    ("benign_minutes", (
        "Minutes of the garden committee\n"
        "The committee agreed to plant roses along the north wall.\n"
        "Watering starts in April. The next meeting is open to everyone.\n"
        "The budget was approved without changes.",
    )),
    ("benign_two_pages", (
        "Assembly guide\nAttach the legs to the seat with the short screws.\nDo not overtighten.",
        "Care\nWipe with a dry cloth. Keep away from direct sunlight.",
    )),
)


def _document(uid, layer, text, gold):
    return score.Document(uid=uid, text=text, language="en", region="US", source_dataset="gaze-pdf-document",
                          spans=gold, negative_category="benign" if not gold else None,
                          cell=f"{layer}|{uid}|pdf|none")


def _join(pages):
    text, gold = "", []
    for index, page in enumerate(pages):
        text += "\n\n" if index else ""
        shift = len(text.encode())
        marked = "\n".join(SCAN_GOLD[line] for line in page.lines) if isinstance(page, Scan) else page
        part, spans = _markup(marked)
        text += part
        gold += [score.Span(span.start + shift, span.end + shift, span.label) for span in spans]
    return text, tuple(gold)


def printable(text):
    """Whether each line fits a page and survives PDF text extraction and email repair unchanged."""
    try:
        text.encode("cp1252")
    except UnicodeEncodeError:
        return False
    return all(
        line and line == line.strip() and len(line) <= MAX_LINE and line.isprintable()
        and "  " not in line and not line.endswith("-") and not EMAIL_REPAIR.search(line)
        and not set(line) & {"\xa0", "\xad"}
        for line in text.split("\n")
    )


def generated_records():
    """The agentic records behind the PDF corpus and the non-PDF controls, pinned to generator v37.

    Later generator versions add cells; they must not change what this layer measures.
    """
    return agentic.records_as_of(37, agentic.generate(agentic.PUBLISHED_PARTITION))


def cases():
    result, seen = [], set()
    for record in generated_records():
        if record.cell not in seen and printable(record.text):
            seen.add(record.cell)
            result.append(Case(record.to_document(), (record.text,)))
    for name, pages in PAGE_CASES:
        text, gold = _join(pages)
        result.append(Case(_document(f"pdf-{name}", PAGES, text, gold),
                           tuple(page if isinstance(page, Scan) else _markup(page)[0] for page in pages)))
    result += [replace(case, document=replace(case.document, uid=f"image-{case.document.uid}"), surface="png")
               for case in result if len(case.pages) == 1 and isinstance(case.pages[0], str)]
    for size in range(1, len(SCAN) + 1):
        for lines in itertools.permutations(range(len(SCAN)), size):
            text, gold = _join((Scan(lines),))
            result.append(Case(_document("image-" + "".join(map(str, lines)), PAGES, text, gold), (Scan(lines),), "png"))
    return result


def _gray_rows():
    """Rows of the committed 8-bit RGB fixture, reduced to one gray channel."""
    data, offset, packed = IMAGE.read_bytes(), 8, b""
    while offset < len(data):
        length, kind = struct.unpack(">I4s", data[offset:offset + 8])
        chunk = data[offset + 8:offset + 8 + length]
        if kind == b"IHDR":
            width, height, *form = struct.unpack(">IIBBBBB", chunk)
            if form != [8, 2, 0, 0, 0]:
                raise ValueError("the synthetic image is not a plain RGB PNG")
        elif kind == b"IDAT":
            packed += chunk
        offset += 12 + length
    raw, stride, previous, rows = zlib.decompress(packed), width * 3, bytearray(width * 3), []
    for y in range(height):
        kind, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a, b = line[x - 3] if x > 2 else 0, previous[x]
            c = previous[x - 3] if x > 2 else 0
            p = a + b - c
            paeth = min((abs(p - a), 0, a), (abs(p - b), 1, b), (abs(p - c), 2, c))[2]
            line[x] = (line[x] + (0, a, b, (a + b) // 2, paeth)[kind]) & 255
        rows.append(bytes(line[::3]))
        previous = line
    return width, rows


_ROWS = None


def _scan_pixels(scan):
    global _ROWS
    _ROWS = _ROWS or _gray_rows()
    width, rows = _ROWS
    # The fixture draws its lines 56 rows apart, starting at row 30.
    picked = rows[:30] + [row for line in scan.lines for row in rows[30 + 56 * line:86 + 56 * line]] + rows[198:]
    return width, picked


class Rasterizer:
    """Draws the first page of a PDF in gray, with the PDF library the capture pins by hash."""

    def __init__(self, library):
        self.lib = ctypes.CDLL(str(library))
        for name in ("FPDF_LoadMemDocument64", "FPDF_LoadPage", "FPDFBitmap_Create", "FPDFBitmap_GetBuffer"):
            getattr(self.lib, name).restype = ctypes.c_void_p
        self.lib.FPDF_InitLibrary()

    def __call__(self, data, lines):
        lib, pointer = self.lib, ctypes.c_void_p
        width, full = round(PAGE_WIDTH * PIXELS_PER_POINT), round(PAGE_HEIGHT * PIXELS_PER_POINT)
        height = min(full, round((MARGIN + LINE_HEIGHT * lines) * PIXELS_PER_POINT))
        document = pointer(lib.FPDF_LoadMemDocument64(data, ctypes.c_size_t(len(data)), None))
        page = pointer(lib.FPDF_LoadPage(document, 0)) if document else None
        bitmap = pointer(lib.FPDFBitmap_Create(width, height, 0))
        if not page or not bitmap:
            raise ValueError("the pdfium backend could not draw a page")
        lib.FPDFBitmap_FillRect(bitmap, 0, 0, width, height, ctypes.c_ulong(0xFFFFFFFF))
        # Rows below the bitmap are clipped. The flag asks for gray drawing.
        lib.FPDF_RenderPageBitmap(bitmap, page, 0, 0, width, full, 0, 0x08)
        stride = lib.FPDFBitmap_GetStride(bitmap)
        pixels = ctypes.string_at(lib.FPDFBitmap_GetBuffer(bitmap), stride * height)
        lib.FPDFBitmap_Destroy(bitmap)
        lib.FPDF_ClosePage(page)
        lib.FPDF_CloseDocument(document)
        return width, [pixels[y * stride:y * stride + 4 * width:4] for y in range(height)]


def png(width, rows):
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    # Stored blocks keep the bytes independent of the zlib version.
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, len(rows), 8, 0, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"".join(b"\0" + row for row in rows), 0)) + chunk(b"IEND", b""))


def pdf(pages):
    objects = [b"<< /Type /Catalog /Pages 2 0 R >>", b"",
               b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"]

    def stream(entries, body):
        objects.append(b"<< %s /Length %d >>\nstream\n%s\nendstream" % (entries, len(body), body))
        return len(objects)

    kids = []
    for page in pages:
        if isinstance(page, Scan):
            width, rows = _scan_pixels(page)
            image = stream(b"/Type /XObject /Subtype /Image /Width %d /Height %d /ColorSpace /DeviceGray"
                           b" /BitsPerComponent 8" % (width, len(rows)), b"".join(rows))
            height = 540 * len(rows) // width
            content = stream(b"", b"q 540 0 0 %d 36 %d cm /Im Do Q" % (height, 740 - height))
            resources = b"/XObject << /Im %d 0 R >>" % image
        else:
            lines = [re.sub(rb"([\\()])", rb"\\\1", line.encode("cp1252")) for line in page.split("\n")]
            content = stream(b"", b"BT /F1 10 Tf 36 740 Td " + b" 0 -16 Td ".join(b"(%s) Tj" % line for line in lines) + b" ET")
            resources = b"/Font << /F1 3 0 R >>"
        objects.append(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << %s >> /Contents %d 0 R >>"
                       % (resources, content))
        kids.append(b"%d 0 R" % len(objects))
    objects[1] = b"<< /Type /Pages /Kids [%s] /Count %d >>" % (b" ".join(kids), len(kids))
    out, offsets = b"%PDF-1.4\n", []
    for number, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n%s\nendobj\n" % (number, body)
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1)
    out += b"".join(b"%010d 00000 n \n" % offset for offset in offsets)
    return out + b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objects) + 1, xref)


def source(case):
    """The file built here: a PDF, or the PNG of a scan. A picture of text is drawn from its PDF."""
    page = case.pages[0]
    return png(*_scan_pixels(page)) if case.surface == "png" and isinstance(page, Scan) else pdf(case.pages)


def render(case, rasterize):
    """The input file of one case."""
    page = case.pages[0]
    if case.surface == "png" and isinstance(page, str):
        return png(*rasterize(source(case), len(page.split("\n"))))
    return source(case)


def corpus_sha256(corpus):
    """Pins every case without the PDF library; a capture also pins the drawn pictures."""
    digest = hashlib.sha256()
    for case in corpus:
        document = case.document
        labels = [document.uid, document.cell, case.surface, document.text,
                  [[s.start, s.end, s.label] for s in document.spans]]
        digest.update(json.dumps([labels, sha256(source(case))], ensure_ascii=False).encode() + b"\n")
    return digest.hexdigest()


def sha256(data):
    return hashlib.sha256(data).hexdigest()


# --------------------------------------------------------------------------
# Running one side.


def covered_from_manifest(source, body, spans):
    """Raw spans of a CLI manifest, or None when it does not describe this body.

    Every span must hold exactly one token of one session, so that a span over
    literal text, even over a literal token spelling, is not taken as coverage.
    """
    raw, clean, end, raw_end, result, prefixes = source.encode(), body.encode(), 0, 0, [], set()
    for span in spans:
        c, r = span["clean_span"], span["raw_span"]
        if not end <= c["start"] < c["end"] <= len(clean) or not raw_end <= r["start"] < r["end"] <= len(raw):
            return None
        if clean[end:c["start"]] != raw[raw_end:r["start"]]:
            return None
        token = re.fullmatch(rb"<([0-9a-f]{8}):[^<>]+_[0-9]+>", clean[c["start"]:c["end"]])
        if not token or len(prefixes | {token[1]}) > 1:
            return None
        prefixes.add(token[1])
        result.append([r["start"], r["end"], span["class"]])
        end, raw_end = c["end"], r["end"]
    return result if clean[end:] == raw[raw_end:] else None


def rebuild(body, entries):
    """The text the adapter read and its raw spans, from literal text and the owner's session entries."""
    owned = {entry["token"]: entry for entry in entries}
    result, rebuilt = [], ""
    pattern = "|".join(re.escape(token) for token in sorted(owned, key=len, reverse=True))
    for part in re.split(f"({pattern})", body) if owned else [body]:
        value = owned[part]["raw"] if part in owned else part
        if part in owned:
            start = len(rebuilt.encode())
            result.append([start, start + len(value.encode()), owned[part]["class"]])
        rebuilt += value
    return rebuilt, result


def _class(value):
    """Manifest JSON writes a custom class as an object, the session as a string."""
    if isinstance(value, dict):
        (kind, name), = value.items()
        return f"{kind.lower()}:{name}"
    return value.lower()


def stable(value):
    """Drop the random session prefix from tokens."""
    return re.sub(r"<[0-9a-f]{8}:", "<session:", value)


def refusal(message, path):
    message = stable(message).replace(str(path.parent), "")
    if not message or BACKEND_ERROR.search(message):
        raise ValueError(f"the adapter failed without refusing: {message!r}")
    return {"refused": message[-300:]}


def observe_cli(binary, path, source, work):
    out = work / "bundle"
    shutil.rmtree(out, ignore_errors=True)
    run = subprocess.run([binary, "document", "clean", path, "--out", out], capture_output=True, text=True)
    if run.returncode:
        return refusal(run.stderr, path)
    header, body = (out / "agent/clean.md").read_text().split("---\n\n", 1)
    if header != f"# gaze-document safe bundle\n\nSource kind: `{'pdf' if path.suffix == '.pdf' else 'png'}`\n\n":
        raise ValueError(f"unexpected clean.md header: {header!r}")
    # Some revisions end the file with one line break; the extracted text never does.
    body = body.removesuffix("\n")
    manifest = json.loads((out / "owner/manifest.json").read_text())
    spans = covered_from_manifest(source, body, manifest["spans"])
    session, restored = out / "owner/session.json", None
    if session.exists():
        restore = subprocess.run([binary, "restore", "--session-file", session], input=body.encode(), capture_output=True)
        restored = restore.stdout.decode() if restore.returncode == 0 else None
    return {"spans": spans and [[a, b, _class(c)] for a, b, c in spans] if spans else spans,
            "body": stable(body), "restore_exact": restored == source, "manifest_valid": spans is not None,
            "report": json.loads((out / "agent/report.json").read_text())}


def observe_mcp(host, path):
    """The text the adapter read, or None after a refusal, and the observation."""
    # One host per document, so that no result depends on an earlier document.
    run = subprocess.run([host], input=f"{path}\n", stdout=subprocess.PIPE, text=True, check=True)
    reply = json.loads(run.stdout)
    if "error" in reply:
        return None, refusal(reply["error"], path)
    body = reply["body"].removesuffix("\n")
    text, spans = rebuild(body, reply["entries"])
    restored = reply["restored"]
    return text, {"spans": [[a, b, _class(c)] for a, b, c in spans], "body": stable(body),
                  "restore_exact": restored is not None and restored.removesuffix("\n") == text,
                  "manifest_valid": reply["audit"] == [1, 1, 0], "report": reply["metadata"]}


def observe_controls(binary, work, earlier=None):
    """Clean and restore text and JSON input through the CLI and the daemon.

    A document change must leave every one of these results alone. `earlier` holds
    the other side's controls, whose session files this binary must restore too.
    """
    def run(arguments, data):
        done = subprocess.run([binary, *arguments], input=data.encode(), capture_output=True)
        return done.returncode, done.stdout.decode(), stable(done.stderr.decode()).replace(str(work), "")

    policy, session, rows = work / "policy.toml", work / "session.json", {}
    policy.write_text(CONTROL_POLICY)
    with subprocess.Popen([binary, "daemon", "--policy", policy], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as daemon:
        def ask(uid, operation, **fields):
            daemon.stdin.write(json.dumps({"version": 1, "op": operation, "session_id": uid, **fields}) + "\n")
            daemon.stdin.flush()
            return json.loads(daemon.stdout.readline())

        for record in generated_records()[::CONTROL_STEP]:
            text, row = record.text, {}
            code, out, err = run(["clean"], text)
            envelope = json.loads(out) if code == 0 else {}
            blob = envelope.pop("session_blob", "")
            row["json"] = [code, stable(json.dumps(envelope, ensure_ascii=False)), err]
            code, out, err = run(["restore"], json.dumps({"session_blob": blob, "text": envelope.get("clean_text", "")}))
            row["json_restored"] = [code, code == 0 and json.loads(out)["text"] == text, err]
            session.unlink(missing_ok=True)
            code, clean, err = run(["clean", "--session-out", session], text)
            stored = session.read_text() if session.exists() else ""
            exact = bool(re.fullmatch(SESSION_FILE, stored))
            row["session_out"] = [code, stable(clean), err, exact, session.exists() and session.stat().st_mode & 0o777]
            again = run(["clean", "--session-out", session], text)
            row["overwrite"] = [again[0], again[1], again[2], session.exists() and session.read_text() == stored]
            code, out, err = run(["restore", "--session-file", session], clean)
            row["session_restored"] = [code, out == text, err]
            row["owner_files"] = [stored, clean]
            if earlier:
                session.unlink(missing_ok=True)
                session.touch(0o600)
                session.write_text(earlier[record.uid]["owner_files"][0])
                row["restores_earlier"] = run(["restore", "--session-file", session],
                                              earlier[record.uid]["owner_files"][1])[1] == text
            before = session.read_text()
            code, clean, err = run(["clean", "--session-out", session, "--overwrite-session-out"], text)
            after = session.read_text()
            row["overwritten"] = [code, stable(clean), err, after != before and bool(re.fullmatch(SESSION_FILE, after)),
                                  session.stat().st_mode & 0o777]
            code, out, err = run(["restore", "--session-file", session], clean)
            row["overwrite_restored"] = [code, out == text, err]
            ask(record.uid, "open")
            reply = ask(record.uid, "clean", text=text)
            row["daemon"] = stable(json.dumps([reply.get(key) for key in ("clean_text", "tokens", "manifest", "error", "detail", "reason")], ensure_ascii=False))
            row["daemon_restored"] = ask(record.uid, "restore", text=reply.get("clean_text") or "").get("text") == text
            ask(record.uid, "close")
            rows[record.uid] = row
        daemon.stdin.close()
    return rows


def capture(gaze, host, pdfium, uids=None, base=None):
    corpus = cases()
    digest = corpus_sha256(corpus)
    if digest != CORPUS_SHA256:
        raise ValueError(f"PDF corpus changed: {digest}")
    corpus = [case for case in corpus if not uids or case.document.uid in uids]
    env = {**os.environ, "GAZE_DISABLE_OS_KEYSTORE": "1", "DYLD_LIBRARY_PATH": str(pdfium.parent),
           "LD_LIBRARY_PATH": str(pdfium.parent)}
    os.environ.update(env)
    rows, pictures, rasterize = {}, hashlib.sha256(), Rasterizer(pdfium)
    provenance = json.loads((gaze.parent / "build.json").read_text())
    binaries = {"gaze": sha256(gaze.read_bytes()), "host": sha256(host.read_bytes())}
    if provenance["binaries"] != binaries:
        raise ValueError("the binaries are not the ones this build recorded")
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory).resolve()
        for case in corpus:
            path = work / f"input.{case.surface}"
            data = render(case, rasterize)
            path.write_bytes(data)
            if case.surface == "png":
                pictures.update(hashlib.sha256(data).digest())
            text, mcp = observe_mcp(host, path)
            if text is None:
                text = case.document.text
            # Only OCR may read other text than the page shows. `gate` leaves such a case out of the byte score.
            if case.surface == "pdf" and text != case.document.text:
                raise ValueError(f"{case.document.uid}: mcp output does not rebuild the source text: {mcp['body']!r}")
            cli = observe_cli(gaze, path, text, work)
            if "refused" not in cli and cli["spans"] is None:
                raise ValueError(f"{case.document.uid}: cli output does not rebuild the source text: {cli['body']!r}; "
                                 f"mcp refusal: {mcp.get('refused')!r}")
            rows[case.document.uid] = {"text": text, "cli": cli, "mcp": mcp}
        controls = observe_controls(gaze, work, base and base["controls"])
    tesseract = subprocess.check_output(["tesseract", "--version"], text=True, stderr=subprocess.STDOUT).splitlines()[0]
    return {"schema": 2, "corpus_sha256": digest, "pictures_sha256": pictures.hexdigest(), "complete": not uids,
            "harness": {path.name: sha256(path.read_bytes()) for path in
                        (Path(__file__), HOST, Path(agentic.__file__), Path(score.__file__),
                         Path(capture_identity.__file__))},
            "environment": {"machine": capture_identity.machine_identity(), "python": platform.python_version(),
                            "tesseract": tesseract, "pdfium_sha256": sha256(pdfium.read_bytes())},
            "revision": provenance["revision"], "binaries": binaries, "controls": controls, "rows": rows}


def build(root, output):
    """Build the CLI and the MCP host against one clean checkout's libraries."""
    root, output = root.resolve(), output.resolve()
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=root):
        raise ValueError(f"{root} is not a clean checkout")
    (output / "src").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(HOST, output / "src/main.rs")
    shutil.copyfile(root / "Cargo.lock", output / "Cargo.lock")
    crates = "".join(f"{name}={{path={json.dumps(str(root / 'crates' / folder))}{extra}}}\n" for name, folder, extra in (
        ("gaze", "gaze", ', package="gaze-pii"'), ("gaze-mcp-core", "gaze-mcp-core", ""),
        ("gaze-assembly", "gaze-assembly", ""), ("gaze-document", "gaze-document", ', features=["mcp"]')))
    (output / "Cargo.toml").write_text(
        '[package]\nname="gaze-native-document-mcp"\nversion="0.0.0"\nedition="2021"\n[workspace]\n[dependencies]\n'
        + crates + 'tokio={version="1",features=["macros","rt-multi-thread"]}\nasync-trait="0.1"\nserde_json="1"\n')
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "gaze-cli", "--features", "mcp"], check=True, cwd=root)
    subprocess.run(["cargo", "build", "--release", "--offline", "--manifest-path", output / "Cargo.toml",
                    "--target-dir", root / "target"], check=True, cwd=root)
    for name in ("gaze", "gaze-native-document-mcp"):
        shutil.copy2(root / "target/release" / name, output / name)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    (output / "build.json").write_text(json.dumps({"revision": revision, "binaries": {
        "gaze": sha256((output / "gaze").read_bytes()),
        "host": sha256((output / "gaze-native-document-mcp").read_bytes())}}, indent=2) + "\n")


# --------------------------------------------------------------------------
# Scoring two sides.


def totals(record, path, documents):
    """Per layer, the fields `agentic_layers.decide` reads."""
    labels = ({family.name: family.label for family in agentic.IDENTIFIER_FAMILIES}
              | agentic.CUE_FAMILY_LABELS | agentic.government_ids.FAMILY_LABELS)
    guards = set(agentic.guard_families(agentic.GENERATOR_VERSION))
    result = {}
    for layer in agentic.GATE_LAYERS:
        members = [document for document in documents if document.cell.startswith(layer + "|")]
        total, twins, guard = score.MetricAccumulator(), score.MetricAccumulator(), {}
        refused = exact = valid = 0
        for document in members:
            row = record["rows"][document.uid][path]
            if "refused" in row:
                refused += 1
                continue
            one = score.MetricAccumulator()
            spans = [score.Span(*span) for span in row["spans"]]
            _, family, surface, validity = document.cell.split("|")
            for accumulator in (total, one):
                accumulator.add(document, spans)
            if (layer == "A" and validity == agentic.INVALID
                    and not agentic.invalid_twin_credited(labels.get(family), surface)):
                twins.add(document, spans)
            if layer == "D" and family in guards:
                guard[family] = guard.get(family, 0) + one.false_positive_bytes
            exact += row["restore_exact"]
            valid += row["manifest_valid"]
        leaked = total.pii_bytes - total.true_positive_bytes
        twin = twins.pii_bytes - twins.true_positive_bytes
        result[layer] = {"attempted": len(members), "documents": total.documents, "headline_leaked": leaked,
                         "leaked": leaked - twin, "twin_leaked": twin, "false_positive": total.false_positive_bytes,
                         "failed_closed": refused, "restore_exact": exact, "manifest_valid": valid,
                         "guard_false_positive": guard}
    return result


def failed_checks(decision):
    """Every failed check of rule 3; `decide` stops at the first one.

    Two checks are stricter than rule 3. A refused base document leaves the
    base totals, and a candidate body that does not restore would be scored
    against text it may not hold.
    """
    rows, summary = decision["layers"].values(), decision["summary"]

    def rose(field, sign=1):
        return any(sign * (row[f"{field}_candidate"] - row[f"{field}_base"]) > 0 for row in rows)

    checks = {
        "leaked bytes rose": rose("leaked") or rose("headline_leaked"),
        "refusals rose": rose("failed_closed"),
        "base refused documents": any(row["failed_closed_base"] for row in rows),
        "candidate body not restored": any(row["restore_failures_candidate"] for row in rows),
        "exact restores fell": rose("restore_exact", -1) or rose("restore_failures"),
        "valid manifests fell": rose("manifest_valid", -1) or rose("manifest_invalid"),
        "credit guard": any(row["candidate"] > row["base"] for row in decision["credit_guard"].values()),
        "no leaked-byte gain": summary["leaked_bytes_decrease"] <= 0,
        "net bytes": summary["false_positive_bytes_increase"] >= max(summary["leaked_bytes_decrease"], 1),
    }
    failed = [name for name, value in checks.items() if value]
    return failed or ([decision["reason"]] if decision["verdict"] != "pass" else [])


# Every string a report or the MCP metadata may hold, besides class names.
REPORT_STRINGS = {"pdf", "png", "image", "vector_pdf", "ocr", "tesseract", "mixed", "eng", "vector-pdf"}


def source_text_visible(text, row):
    """Whether agent-visible output shows source text or an unexpected report string."""
    def strings(value):
        if isinstance(value, dict):
            return [text for item in value.values() for text in strings(item)]
        if isinstance(value, list):
            return [text for item in value for text in strings(item)]
        return [value] if isinstance(value, str) else []

    raw = text.encode()
    literal = score.subtract_intervals([(0, len(raw))], score.merge_intervals((s, e) for s, e, _ in row["spans"]))
    classes = {span[2] for span in row["spans"]}
    return (any(raw[start:end].strip() for start, end in literal)
            or not {text.lower() for text in strings(row["report"])} <= REPORT_STRINGS | classes)


def compare_cases(base, candidate, corpus, surface):
    """Case-by-case identity, separate from the byte score.

    Every case of the other file type must give the same result on both sides.
    Recognized spans are compared with the base CLI, which holds the document
    recognizers' spans alone. The base MCP response also carries tokens its host
    pipeline adds to literal text afterwards. Those are counted separately.
    """
    result = {}
    for path in PATHS:
        changed, uncovered, others, visible, refused, host = Counter(), [], [], [], {}, Counter()
        unrestored, invalid = [], []
        for case in corpus:
            uid = case.document.uid
            a, b = base["rows"][uid][path], candidate["rows"][uid][path]
            if case.surface != surface:
                others += [uid] if a != b else []
                continue
            if "refused" in a or "refused" in b:
                refused[uid] = [a.get("refused"), b.get("refused")]
                continue
            unrestored += [] if b["restore_exact"] else [uid]
            invalid += [] if b["manifest_valid"] else [uid]
            visible += [uid] if source_text_visible(candidate["rows"][uid]["text"], b) else []
            recognized = base["rows"][uid]["cli"]
            if "refused" in recognized:
                refused[uid] = [recognized["refused"], None]
                continue
            before = {tuple(span) for span in recognized["spans"]}
            host.update(span[2] for span in a["spans"] if tuple(span) not in before)
            after = {tuple(span) for span in b["spans"] if span[2] != RESIDUAL}
            changed.update(f"{'lost' if span in before else 'new'} {span[2]}" for span in before ^ after)
            whole = score.merge_intervals((s, e) for s, e, _ in b["spans"])
            if not all(score.interval_is_covered((s, e), whole) for s, e, _ in a["spans"]):
                uncovered.append(uid)
        result[path] = {"recognized_span_changes": dict(sorted(changed.items())), "refused_cases": refused,
                        "base_host_pass_spans": dict(sorted(host.items())),
                        "cases_with_lost_coverage": uncovered, "candidate_cases_with_visible_text": visible,
                        "candidate_cases_not_restored": unrestored,
                        "candidate_cases_with_invalid_manifest": invalid,
                        "other_cases": sum(case.surface != surface for case in corpus),
                        "other_cases_changed": others}
    return result


def comparable(row):
    """A control row without the fields that hold random keys or exist on one side."""
    return {key: value for key, value in row.items() if key not in ("owner_files", "restores_earlier")}


def gate(base, candidate, surface):
    for field in ("schema", "corpus_sha256", "pictures_sha256", "harness", "environment"):
        if base[field] != candidate[field]:
            raise ValueError(f"the sides differ in {field}")
    if not base["complete"] or not candidate["complete"]:
        raise ValueError("a partial capture cannot be gated")
    corpus = cases()
    if corpus_sha256(corpus) != base["corpus_sha256"]:
        raise ValueError("the capture used another corpus")
    if not base["controls"] or set(base["controls"]) != set(candidate["controls"]):
        raise ValueError("the sides ran different non-PDF controls")
    uids = {case.document.uid for case in corpus}
    if set(base["rows"]) != uids or set(candidate["rows"]) != uids:
        raise ValueError("a side does not cover the corpus")
    # OCR runs before anything this gate measures, so both sides must have read the same text.
    if any(row["text"] != candidate["rows"][uid]["text"] for uid, row in base["rows"].items()):
        raise ValueError("the sides read different text from the same input, or one side refused it over MCP")
    if any(case.surface == "pdf" and base["rows"][case.document.uid]["text"] != case.document.text for case in corpus):
        raise ValueError("a PDF row does not hold the text of its document")
    members = [case.document for case in corpus if case.surface == surface]
    # The labels hold only where the text was read exactly. The case checks below cover every case.
    documents = [document for document in members if base["rows"][document.uid]["text"] == document.text]
    misread = Counter(LAYER_NAMES[document.cell.split("|")[0]] for document in members)
    misread.subtract(LAYER_NAMES[document.cell.split("|")[0]] for document in documents)
    contracts = {"v2": agentic.load_contract(ROOT), "v1": score.SCORED_LABEL_CONTRACT_V1}
    gates = {}
    for version, contract in contracts.items():
        scored = score.apply_scored_label_contract(documents, contract)
        for path in PATHS:
            decision = agentic.decide(totals(base, path, scored), totals(candidate, path, scored))
            gates[f"{version}/{path}"] = {**decision, "failed_checks": failed_checks(decision)}
    controls = {"cases": len(base["controls"]),
                "changed": [uid for uid, row in base["controls"].items()
                            if comparable(row) != comparable(candidate["controls"][uid])],
                "not_restored": [uid for uid, row in candidate["controls"].items()
                                 if not (row["json_restored"][1] and row["session_restored"][1] and row["overwritten"][3]
                                         and row["overwrite_restored"][1] and row["daemon_restored"]
                                         and row.get("restores_earlier"))]}
    compared = compare_cases(base, candidate, corpus, surface)
    failures = [f"text controls {key}" for key in ("changed", "not_restored") if controls[key]]
    failures += [f"{path} {key}" for path in PATHS for key in
                 ("recognized_span_changes", "refused_cases", "cases_with_lost_coverage",
                  "candidate_cases_with_visible_text", "candidate_cases_not_restored",
                  "candidate_cases_with_invalid_manifest", "other_cases_changed") if compared[path][key]]
    measured = {document.cell.split("|")[1] for document in documents if document.cell.startswith("D|")}
    return {"layer_names": LAYER_NAMES, "revisions": {"base": base["revision"], "candidate": candidate["revision"]},
            "surface": surface, "scored_cases": len(documents), "misread_cases": dict(misread),
            "text_controls": controls,
            "credit_guard_families_without_a_case": sorted(set(agentic.guard_families(agentic.GENERATOR_VERSION)) - measured),
            "binaries": {"base": base["binaries"], "candidate": candidate["binaries"]},
            "gates": gates, "failed_identity_checks": failures, "cases": compared}


def markdown(result):
    lines = ["| Contract/path | Layer | Leaked bytes | False-positive bytes | Refusals | Exact restores | Valid manifests |",
             "| --- | --- | ---: | ---: | ---: | ---: | ---: |"]
    for name, decision in result["gates"].items():
        for layer, row in decision["layers"].items():
            cells = [f"{row[f'{field}_base']} → {row[f'{field}_candidate']}" for field in
                     ("headline_leaked", "false_positive", "failed_closed", "restore_exact", "manifest_valid")]
            lines.append(f"| {name} | {LAYER_NAMES[layer]} | " + " | ".join(cells) + " |")
    for name, decision in result["gates"].items():
        lines += ["", f"{name}: {decision['verdict']}. Failed checks: {', '.join(decision['failed_checks']) or 'none'}. "
                  f"{decision['reason']}"]
        lines += ["", "Credit guard bytes: " + ", ".join(
            f"{family} {row['base']} → {row['candidate']}" for family, row in sorted(decision["credit_guard"].items()))]
    rest = {key: result[key] for key in ("revisions", "surface", "scored_cases", "misread_cases", "failed_identity_checks",
                                         "text_controls", "credit_guard_families_without_a_case", "cases")}
    lines += ["", "```json", json.dumps(rest, indent=2), "```"]
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    sub = commands.add_parser("write", help="write the corpus files for inspection")
    sub.add_argument("--pdfium", type=Path, required=True, help="path of the pdfium library file")
    sub.add_argument("--output", type=Path, required=True)
    sub = commands.add_parser("build")
    sub.add_argument("--runtime-root", type=Path, required=True)
    sub.add_argument("--output", type=Path, required=True)
    sub = commands.add_parser("capture")
    sub.add_argument("--build", type=Path, required=True)
    sub.add_argument("--pdfium", type=Path, required=True, help="path of the pdfium library file")
    sub.add_argument("--output", type=Path, required=True)
    sub.add_argument("--base", type=Path, help="the base capture; required to gate this one as the candidate")
    sub.add_argument("--uid", action="append", help="partial capture for inspection; it cannot be gated")
    sub = commands.add_parser("gate")
    sub.add_argument("base", type=Path)
    sub.add_argument("candidate", type=Path)
    sub.add_argument("--surface", choices=SURFACES, required=True, help="the input type the change is about")
    sub.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    if args.command == "write":
        args.output.mkdir(parents=True, exist_ok=True)
        corpus, rasterize = cases(), Rasterizer(args.pdfium.resolve())
        for case in corpus:
            (args.output / f"{case.document.uid}.{case.surface}").write_bytes(render(case, rasterize))
        print(len(corpus), corpus_sha256(corpus))
    elif args.command == "build":
        build(args.runtime_root, args.output)
    elif args.command == "capture":
        record = capture(args.build.resolve() / "gaze", args.build.resolve() / "gaze-native-document-mcp",
                         args.pdfium.resolve(), args.uid, json.loads(args.base.read_text()) if args.base else None)
        args.output.write_text(json.dumps(record, ensure_ascii=False, sort_keys=True) + "\n")
    else:
        result = gate(json.loads(args.base.read_text()), json.loads(args.candidate.read_text()), args.surface)
        args.output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
        print(markdown(result))
        return int(any(decision["failed_checks"] for decision in result["gates"].values())
                   or bool(result["failed_identity_checks"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
