#!/usr/bin/env python3
"""Doc-lint guard (rule 31).

Docs are the spec (AGENTS §1), but nothing checked them against the repo, so
dead references accumulated and only surfaced by hand (the 2026-10-13 audit:
`bench/sdk-routes.txt`, `bench/webui-routes.txt`, `scripts/pgo-build.sh` all
referenced but gone; two `K-IMPORT` rows; a `D-VCS-NOAPPLY` divergence still
listed after it was removed).

This checks the top-level spec docs for mechanically-detectable staleness:

  1. A backticked repo-relative path (`bench/…`, `scripts/…`, `crates/…`,
     `deploy/…`, `.github/…`, `testdata/…`, `.cargo/…`) with a file extension
     must exist on disk. Directory-only refs (no extension) are skipped.
  2. A `rule N` / `rules N` reference in prose must name a rule that actually
     exists (a `rule N` marker in scripts/check-guards.sh, or a registered
     external-rule number). Retired-rule mentions must say "retired".
  3. The `D-<NAME>` divergence tokens cited in docs must not name a divergence
     that a doc explicitly marks as removed elsewhere (cross-doc). We only
     check the obvious form: a token that appears in a "removed" sentence
     somewhere AND is asserted as "current"/"known" elsewhere is flagged only
     when both occur in SECURITY.md (the "current known divergences" list).

Usage: scripts/check-docs.py [--selftest]
Exit 0 + summary on success; exit 1 on any finding.
--selftest plants a dead path / a bogus rule ref and requires detection.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOCS = sorted(
    p.name
    for p in (__import__("pathlib").Path(ROOT).glob("*.md"))
)
PREFIXES = ("bench/", "scripts/", "crates/", "deploy/", ".github/", "testdata/", ".cargo/")
# file-like tokens: something/with/a/dot.ext
TOKEN = re.compile(r'`([A-Za-z0-9_][A-Za-z0-9_./-]*\.[A-Za-z0-9]+)`')
RULE_REF = re.compile(r'\brule s?(\d+)\b')

# External rules that live in another script (number -> where). Rule numbers
# implemented as markers in check-guards.sh are discovered dynamically.
EXTERNAL_RULES: dict[int, str] = {}  # e.g. {26: "soak-gate.sh"} — keep empty if all inline


def existing_guard_rules() -> set[int]:
    rules: set[int] = set()
    guards = os.path.join(ROOT, "scripts", "check-guards.sh")
    if os.path.isfile(guards):
        text = open(guards, encoding="utf-8", errors="ignore").read()
        rules |= {int(m.group(1)) for m in re.finditer(r'\brule (\d+)\b', text)}
        # header comment enumerates "^#   N." lines too
        for line in text.splitlines():
            m = re.match(r'#\s+(\d+)[,.]?', line)
            if m:
                rules.add(int(m.group(1)))
    rules |= set(EXTERNAL_RULES)
    return rules


def gitignored_dirs() -> tuple[str, ...]:
    """Directory prefixes from .gitignore (runtime artifacts that legitimately
    do not exist in a clean checkout, e.g. bench/drift/)."""
    out: list[str] = []
    gi = os.path.join(ROOT, ".gitignore")
    if os.path.isfile(gi):
        for line in open(gi, encoding="utf-8", errors="ignore"):
            line = line.strip()
            if not line or line.startswith("#") or line.startswith("!"):
                continue
            if line.endswith("/") and "/" in line:
                out.append(line)
    return tuple(out)


IGNORED = gitignored_dirs()


# A doc path may carry a `<placeholder>` leaf (a generated artifact named by the
# build, e.g. the tag in `assets/webui/<tag>.pack.zst`). The exact token is not
# a real file, but the DIRECTORY must still exist: otherwise moving the assets
# turns the doc into a lie and the token regex (which needs a file extension)
# quietly skips it. This is the 2026-10-18 THIRD-PARTY.md finding.
PLACEHOLDER = re.compile(r'`([A-Za-z0-9_][A-Za-z0-9_./-]*)<[A-Za-z0-9_-]+>([A-Za-z0-9_./-]*)`')

# Reader-facing docs: what someone sees before they clone the repo.
EM_DASH_DOCS = ("README.md", "SECURITY.md", "CONTRIBUTING.md")


def check_dead_placeholder_dirs() -> list[str]:
    bad: list[str] = []
    for name in DOCS:
        path = os.path.join(ROOT, name)
        for i, line in enumerate(open(path, encoding="utf-8", errors="ignore"), 1):
            for m in PLACEHOLDER.finditer(line):
                p = m.group(1) + "PLACEHOLDER" + m.group(2)
                if not p.startswith(PREFIXES):
                    continue
                if any(p.startswith(d) for d in IGNORED):
                    continue
                # the directory that must exist is everything before the
                # placeholder segment
                head = m.group(1)
                d = os.path.dirname(head.rstrip("/"))
                while d and not os.path.isdir(os.path.join(ROOT, d)):
                    nd = os.path.dirname(d)
                    if nd == d:
                        break
                    d = nd
                # require the deepest existing prefix to be the dir we expect,
                # i.e. the placeholder's own directory must exist
                want = head.rstrip("/")
                if want and not os.path.isdir(os.path.join(ROOT, want)):
                    bad.append(
                        f"{name}:{i}: placeholder path `{p}` names directory "
                        f"`{want}` that does not exist"
                    )
    return bad


def check_dead_paths() -> list[str]:
    bad: list[str] = []
    for name in DOCS:
        path = os.path.join(ROOT, name)
        for i, line in enumerate(open(path, encoding="utf-8", errors="ignore"), 1):
            for m in TOKEN.finditer(line):
                p = m.group(1)
                if not p.startswith(PREFIXES):
                    continue
                if any(p.startswith(d) for d in IGNORED):
                    continue  # gitignored runtime artifact (bench/drift/, …)
                if not os.path.exists(os.path.join(ROOT, p)):
                    bad.append(f"{name}:{i}: dead repo path `{p}`")
    bad.extend(check_dead_placeholder_dirs())
    return bad


def check_rule_refs() -> list[str]:
    bad: list[str] = []
    known = existing_guard_rules()
    for name in DOCS:
        path = os.path.join(ROOT, name)
        for i, line in enumerate(open(path, encoding="utf-8", errors="ignore"), 1):
            for m in RULE_REF.finditer(line):
                n = int(m.group(1))
                if n in known:
                    continue
                # a mention that explicitly says "retired" is allowed
                if "retired" in line.lower():
                    continue
                bad.append(f"{name}:{i}: references guard rule {n}, which is not implemented")
    return bad


def check_removed_divergence() -> list[str]:
    """SECURITY.md's current-divergence list must not name a token that another
    doc marks as removed."""
    sec = os.path.join(ROOT, "SECURITY.md")
    if not os.path.isfile(sec):
        return []
    removed: set[str] = set()
    for name in DOCS:
        for line in open(os.path.join(ROOT, name), encoding="utf-8", errors="ignore"):
            if "removed" in line.lower():
                removed |= set(re.findall(r"D-[A-Z0-9-]+", line))
    bad: list[str] = []
    text = open(sec, encoding="utf-8", errors="ignore").read()
    # only the "Current known divergences" section
    idx = text.find("Current known divergences")
    section = text[idx:] if idx >= 0 else text
    for tok in set(re.findall(r"D-[A-Z0-9-]+", section)):
        if tok in removed:
            bad.append(f"SECURITY.md: lists {tok} as a current divergence but it is marked removed")
    return bad


def check_closed_divergence_reopened() -> list[str]:
    """A `D-*` token DECLARED closed must not be re-listed as a CURRENT
    divergence anywhere else.

    The 2026-10-18 finding: `V2-PARITY-PLAN.md` still described
    `D-PLUGIN-INVENTORY` as "plugin list honestly empty" months after the
    divergence was closed in code. The pre-existing check only cross-read
    SECURITY.md and only against "removed" tokens, so the contradiction passed.

    A CLOSURE is `D-X: CLOSED` or `D-X … CLOSED` where CLOSED attaches to
    X — NOT the word "closed" anywhere on the line. Two shapes that produced
    false positives when this was coarse (do not re-introduce):
      * `... (closes D-TOOLS-TASK)` — English verb describing the work, the
        token is the divergence the row is ABOUT, not a closure marker;
      * `- D-RPC: CLOSED ... (see D-WEBSEARCH)` — D-RPC is closed, D-WEBSEARCH
        is a separate token that happens to share the line.
    So: the marker must follow its own token, and only the FIRST token on a
    declaring line counts.
    """
    closed: dict[str, str] = {}
    decl = re.compile(r"\b(D-[A-Z0-9-]+)\b[^|]{0,80}?\bCLOSED\b")
    for name in DOCS:
        path = os.path.join(ROOT, name)
        if not os.path.isfile(path):
            continue
        for lineno, line in enumerate(
            open(path, encoding="utf-8", errors="ignore"), start=1
        ):
            m = decl.search(line)
            if m:
                closed.setdefault(m.group(1), f"{name}:{lineno}")

    if not closed:
        return []

    # Whole-token membership: `D-WEBSEARCH` must NOT match `D-WEBSEARCH-PARTIAL`
    # (the base divergence closed; the -PARTIAL residual is current — the 2026-10-18
    # false positive). A token appears in a line only as its own bracketed word.
    def mentions(line: str, tok: str) -> bool:
        return re.search(r"(?<![A-Z0-9-])" + re.escape(tok) + r"(?![A-Z0-9-])", line) is not None

    bad: list[str] = []
    for name in DOCS:
        path = os.path.join(ROOT, name)
        if not os.path.isfile(path):
            continue
        for lineno, line in enumerate(
            open(path, encoding="utf-8", errors="ignore"), start=1
        ):
            for tok, where in closed.items():
                if f"{name}:{lineno}" == where:
                    continue
                if not mentions(line, tok):
                    continue
                low = line.lower()
                if "closed" in low or "removed" in low or "superseded" in low:
                    continue
                bad.append(
                    f"{name}:{lineno}: lists {tok} as current, but it is declared "
                    f"CLOSED at {where} (rule 31)"
                )
                break
    return bad


def check_em_dashes() -> list[str]:
    """House style: no em dashes in user-facing docs.

    Em dashes are the clearest tell of machine-written prose, and the README is
    the page every visitor reads. Scope is the reader-facing documents; internal
    design notes keep their prose untouched so this stays a style rule, not a
    rewrite of the specification.
    """
    findings = []
    for name in EM_DASH_DOCS:
        path = os.path.join(ROOT, name)
        if not os.path.isfile(path):
            continue
        with open(path, encoding="utf-8") as f:
            for lineno, line in enumerate(f, 1):
                if "\u2014" in line or "\u2013" in line:
                    findings.append(f"{name}:{lineno}: em dash in a reader-facing doc")
    return findings


def check_divergence_undeclared() -> list[str]:
    """A `D-*` token used in source must appear in `PLAN.md`.

    Divergences are the contract with the reader: a named behaviour difference
    with a reason. `websearch.rs` carried `D-WEBSEARCH-PARTIAL` in its header
    while the ledger had no such row, so the claim "every divergence is listed
    in PLAN.md §17" was false in the one place a reader would check it. Tokens
    that exist but are recorded only inside a crate README are still invisible
    from the ledger, which is what this catches.

    Scope: `crates/**/*.rs`, `*.mjs`, and crate READMEs. A token must appear as a
    whole token in PLAN.md. `D-WEBSEARCH` is accepted when `D-WEBSEARCH-PARTIAL`
    is declared (prefix families), matching how the ledger groups them.
    """
    plan_path = os.path.join(ROOT, "PLAN.md")
    if not os.path.isfile(plan_path):
        return ["PLAN.md is missing; the divergence ledger cannot be checked"]
    ledger = set(re.findall(r"D-[A-Z][A-Z0-9-]{2,}", open(plan_path, encoding="utf-8").read()))
    findings = []
    seen: dict[str, set[str]] = {}
    import pathlib

    crates = pathlib.Path(ROOT) / "crates"
    for path in list(crates.rglob("*.rs")) + list(crates.rglob("*.mjs")):
        if "target" in path.parts:
            continue
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        # A token must stand alone: `READ-ONLY` contains `D-ONLY` and
        # `THIRD-PARTY` contains `D-PARTY`, neither of which is a divergence.
        for tok in re.findall(r"(?<![A-Za-z])D-[A-Z][A-Z0-9-]{2,}(?![A-Za-z])", text):
            # Ignore a token that is only a prefix of a longer declared one.
            if tok in ledger or any(t.startswith(tok + "-") for t in ledger):
                continue
            # ...or one that a longer form in the same file defines/mentions.
            seen.setdefault(tok, set()).add(str(path.relative_to(ROOT)))
    for tok in sorted(seen):
        sites = ", ".join(sorted(seen[tok])[:3])
        findings.append(
            f"{sites}: names {tok}, which has no row in PLAN.md (undeclared divergence)"
        )
    return findings


def _spec_op_count(path: str) -> int:
    import json
    d = json.load(open(path, encoding="utf-8"))
    n = 0
    for item in d.get("paths", {}).values():
        for m in item:
            if m.lower() in ("get", "post", "put", "patch", "delete", "head", "options"):
                n += 1
    return n


def check_docs_index() -> list[str]:
    """Every top-level doc must be listed in docs-README.md (AGENTS §1)."""
    idx = os.path.join(ROOT, "docs-README.md")
    if not os.path.isfile(idx):
        return ["docs-README.md missing"]
    text = open(idx, encoding="utf-8", errors="ignore").read()
    bad = []
    for name in sorted(os.path.basename(p) for p in __import__("pathlib").Path(ROOT).glob("*.md")):
        if name == "docs-README.md":
            continue
        if f"`{name}`" not in text:
            bad.append(f"docs-README.md: top-level doc `{name}` is not indexed")
    return bad


def check_agents_doc_map_dupes() -> list[str]:
    p = os.path.join(ROOT, "AGENTS.md")
    if not os.path.isfile(p):
        return []
    bad = []
    counts: dict[str, int] = {}
    in_map = False
    for i, line in enumerate(open(p, encoding="utf-8", errors="ignore"), 1):
        if line.startswith("## 1. Documentation map"):
            in_map = True
            continue
        if in_map and line.startswith("## "):
            break
        if in_map and line.startswith("| `"):
            m = re.match(r"\| `([^`]+)`", line)
            if m:
                counts[m.group(1)] = counts.get(m.group(1), 0) + 1
    for name, n in counts.items():
        if n > 1:
            bad.append(f"AGENTS.md: doc-map row for `{name}` appears {n} times")
    return bad


def _fenced_blocks(text: str, lang: str):
    out = []
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        if lines[i].strip() == f"```{lang}":
            j = i + 1
            while j < len(lines) and not lines[j].strip().startswith("```"):
                j += 1
            out.append((i + 1, "\n".join(lines[i + 1 : j])))
            i = j + 1
        else:
            i += 1
    return out


def check_toml_sections() -> list[str]:
    """Every TOML section shown in docs must exist in the server config parser."""
    bad = []
    server = open(os.path.join(ROOT, "crates/ocserve-cli/src/server_config.rs"), encoding="utf-8", errors="ignore").read()
    allowed = set(re.findall(r"^\s*pub\s+([a-z_]+)\s*:", server, re.M))
    allowed.add("server")
    for name in DOCS:
        text = open(os.path.join(ROOT, name), encoding="utf-8", errors="ignore").read()
        for lineno, block in _fenced_blocks(text, "toml"):
            for sec in re.findall(r"^\s*\[([a-zA-Z0-9_.-]+)\]", block, re.M):
                base = sec.split(".")[0]
                if base not in allowed:
                    bad.append(f"{name}:{lineno}: TOML section [{sec}] does not exist in ServerCfg")
    return bad


def check_changelog_dupes() -> list[str]:
    p = os.path.join(ROOT, "CHANGELOG.md")
    if not os.path.isfile(p):
        return []
    seen: dict[str, int] = {}
    bad = []
    for i, line in enumerate(open(p, encoding="utf-8", errors="ignore"), 1):
        if line.startswith("- "):
            k = line.strip()
            if k in seen:
                bad.append(f"CHANGELOG.md:{i}: duplicate bullet also at line {seen[k]}")
            else:
                seen[k] = i
    return bad


def check_metric_names() -> list[str]:
    """Metric identifiers named in the SRE metric table must exist in source."""
    import pathlib
    sre = os.path.join(ROOT, "SRE.md")
    if not os.path.isfile(sre):
        return []
    src = []
    for f in pathlib.Path(ROOT, "crates").rglob("*.rs"):
        src.append(f.read_text(encoding="utf-8", errors="ignore"))
    blob = "\n".join(src)
    # explicit documented gaps (not emitted today)
    allow = {
        "query_duration_seconds", "checkpoint_duration_seconds",
        "blob_orphans", "blob_missing_total",
    }
    bad = []
    for i, line in enumerate(open(sre, encoding="utf-8", errors="ignore"), 1):
        if not line.startswith("|") or "|" not in line[1:]:
            continue
        cell = line.split("|")[1]
        if "`" not in cell:
            continue
        for tok in re.findall(r"`([a-z][a-z0-9_]+)(?:\{[^`]*\})?(?:\s*[,/]\s*`[a-z][a-z0-9_]+`(?:\{[^`]*\})?)*`?", cell):
            for name in re.findall(r"[a-z][a-z0-9_]+", tok):
                if name in ("route", "method", "provider", "model", "result", "part", "source", "type", "dir", "op", "reason", "hook", "dropped", "bucket", "finish", "mode", "usage"):
                    continue
                if name in allow:
                    continue
                if name.startswith(("ocserve_", "llm_", "sse_", "query_", "checkpoint_", "blob_")):
                    if name not in blob:
                        bad.append(f"SRE.md:{i}: metric `{name}` is not emitted anywhere in crates/")
    return bad


def check_current_pins() -> list[str]:
    """README/PLAN must state the pins currently in source, and generated env doc
    must not carry a hand-edited stale v2-only count."""
    bad = []
    fc = os.path.join(ROOT, "crates/ocserve-llm/src/lib.rs")
    sc = os.path.join(ROOT, "crates/ocserve-core/src/spec.rs")
    if os.path.isfile(fc) and os.path.isfile(sc):
        fv = re.search(r'FREEZE_VERSION: &str = "([^"]+)"', open(fc).read()).group(1)
        vv = re.search(r'V2_TAG: &str = "([^"]+)"', open(sc).read()).group(1)
        for doc in ("README.md", "PLAN.md"):
            path = os.path.join(ROOT, doc)
            if not os.path.isfile(path):
                continue
            text = open(path, encoding="utf-8", errors="ignore").read()
            if fv not in text:
                bad.append(f"{doc}: current v1 pin {fv} is not mentioned")
            if vv not in text:
                bad.append(f"{doc}: current v2 pin {vv} is not mentioned")
    envc = os.path.join(ROOT, "crates/ocserve-core/src/env_contract.rs")
    if os.path.isfile(envc) and "96 v2-only" in open(envc).read():
        bad.append("env_contract.rs: stale '96 v2-only' count (should match v2-only table)")
    v1 = os.path.join(ROOT, "crates/ocserve-core/assets/openapi/v1.json")
    v2 = os.path.join(ROOT, "crates/ocserve-core/assets/openapi/v2.json")
    if os.path.isfile(v1) and os.path.isfile(v2):
        n1, n2 = _spec_op_count(v1), _spec_op_count(v2)
        readme = open(os.path.join(ROOT, "README.md"), encoding="utf-8", errors="ignore").read()
        for label, n in (("v1", n1), ("v2", n2)):
            if f"{n} of {n} operations" not in readme:
                bad.append(f"README.md: coverage count `{n} of {n} operations` ({label}) missing or stale")
    af = os.path.join(ROOT, "scripts/acquire-freeze.sh")
    if os.path.isfile(af) and re.search(r"FREEZE_VERSION:-[0-9]", open(af).read()):
        bad.append("scripts/acquire-freeze.sh: hardcoded freeze default instead of reading FREEZE_VERSION")
    return bad


def run_all() -> list[str]:
    return (
        check_dead_paths()
        + check_rule_refs()
        + check_removed_divergence()
        + check_closed_divergence_reopened()
        + check_em_dashes()
        + check_divergence_undeclared()
        + check_docs_index()
        + check_agents_doc_map_dupes()
        + check_toml_sections()
        + check_changelog_dupes()
        + check_metric_names()
        + check_current_pins()
    )


def selftest() -> int:
    import tempfile
    import shutil

    # plant a dead path ref and a bogus rule ref in a real doc, then restore
    victim = os.path.join(ROOT, DOCS[0])
    backup = victim + ".lintbak"
    shutil.copy2(victim, backup)
    try:
        with open(victim, "a", encoding="utf-8") as f:
            f.write("\n(selftest) `bench/__rule31_missing.txt` and rule 991 mention.\n")
        findings = run_all()
        caught_path = any("__rule31_missing.txt" in x for x in findings)
        caught_rule = any("rule 991" in x for x in findings)
    finally:
        shutil.move(backup, victim)

    # plant a contradiction: declare a divergence CLOSED, then re-list it
    # elsewhere as current (the 2026-10-18 D-PLUGIN-INVENTORY shape).
    decl_victim = os.path.join(ROOT, "PLAN.md")
    list_victim = os.path.join(ROOT, "README.md")
    b1, b2 = decl_victim + ".lintbak", list_victim + ".lintbak"
    shutil.copy2(decl_victim, b1)
    shutil.copy2(list_victim, b2)
    caught_closed = False
    try:
        divergence = "D-RULE31-SELFTEST"
        with open(decl_victim, "a", encoding="utf-8") as f:
            f.write(f"\n- {divergence}: CLOSED — selftest fixture.\n")
        with open(list_victim, "a", encoding="utf-8") as f:
            f.write(f"\n(selftest) {divergence} is a current known limitation.\n")
        caught_closed = any(divergence in x for x in run_all())
    finally:
        shutil.move(b1, decl_victim)
        shutil.move(b2, list_victim)

    # plant a placeholder whose directory does not exist (the THIRD-PARTY shape)
    ph_victim = os.path.join(ROOT, DOCS[0])
    ph_backup = ph_victim + ".lintbak"
    shutil.copy2(ph_victim, ph_backup)
    caught_placeholder = False
    try:
        with open(ph_victim, "a", encoding="utf-8") as f:
            f.write("\n(selftest) `bench/__rule31_missing_dir/<tag>.pack.zst`\n")
        caught_placeholder = any("__rule31_missing_dir" in x for x in run_all())
    finally:
        shutil.move(ph_backup, ph_victim)

    # plant an UNDECLARED divergence token in source and require detection
    # (the 2026-10-26 finding: `websearch.rs` named a divergence the ledger
    # never declared).
    src_victim = os.path.join(ROOT, "crates", "ocserve-http", "src", "v2.rs")
    src_backup = src_victim + ".lintbak"
    shutil.copy2(src_victim, src_backup)
    caught_div = False
    try:
        with open(src_victim, "a", encoding="utf-8") as f:
            f.write("\n// (selftest) D-RULE31-SELFTEST-DIV\n")
        caught_div = any("D-RULE31-SELFTEST-DIV" in x for x in run_all())
    finally:
        shutil.move(src_backup, src_victim)

    # plant an em dash in a reader-facing doc (house style: none)
    em_victim = os.path.join(ROOT, "README.md")
    em_backup = em_victim + ".lintbak"
    shutil.copy2(em_victim, em_backup)
    caught_em = False
    try:
        with open(em_victim, "a", encoding="utf-8") as f:
            f.write("\n(selftest) reader facing \u2014 dash\n")
        caught_em = any("em dash" in x for x in run_all())
    finally:
        shutil.move(em_backup, em_victim)

    # plant an unindexed doc
    probe = os.path.join(ROOT, "__rule31_selftest_doc.md")
    caught_index = False
    try:
        open(probe, "w", encoding="utf-8").write("# selftest\n")
        caught_index = any("__rule31_selftest_doc.md" in x for x in run_all())
    finally:
        if os.path.exists(probe):
            os.remove(probe)

    # plant a nonexistent TOML section in a toml block
    toc_victim = os.path.join(ROOT, "SRE.md")
    toc_backup = toc_victim + ".lintbak"
    shutil.copy2(toc_victim, toc_backup)
    caught_toml = False
    try:
        with open(toc_victim, "a", encoding="utf-8") as f:
            f.write("\n```toml\n[nonexistent]\nx = 1\n```\n")
        caught_toml = any("does not exist in ServerCfg" in x for x in run_all())
    finally:
        shutil.move(toc_backup, toc_victim)

    if (
        caught_path
        and caught_rule
        and caught_closed
        and caught_placeholder
        and caught_div
        and caught_em
        and caught_index
        and caught_toml
    ):
        print(
            "selftest: PASS (dead path + bogus rule ref + reopened closed "
            "divergence + undeclared divergence + dead placeholder dir + em dash "
            "+ unindexed doc + bogus TOML section all detected)"
        )
        return 0
    print(
        f"selftest: FAIL (path={caught_path} rule={caught_rule} closed={caught_closed} "
        f"placeholder={caught_placeholder} undeclared={caught_div} "
        f"em_dash={caught_em} index={caught_index} toml={caught_toml}) - guard is vacuous",
        file=sys.stderr,
    )
    return 1


def main() -> int:
    if "--selftest" in sys.argv:
        return selftest()
    findings = run_all()
    if findings:
        for x in findings:
            print(f"FAIL: {x}")
        print(f"\n{len(findings)} doc staleness finding(s) — fix or correct the doc (rule 31).")
        return 1
    print("ok (no dead doc paths, no dangling guard-rule refs, no stale/reopened divergences, no em dashes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
