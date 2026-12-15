#!/usr/bin/env python3
"""Check required tokens inside a specific Markdown or HTML heading section.

Usage:
  # Check a Markdown section by heading text (backticks optional in source):
  python3 -I tests/tools/doc_section_check.py --markdown <heading-text> <file> <token>...

  # Check an HTML DOM section by heading id (reads HTML from stdin, or --file <path>):
  curl -fsS <url> | python3 -I tests/tools/doc_section_check.py --id <heading-id> <token>...

  # Run fixture-backed self-tests:
  python3 -I tests/tools/doc_section_check.py --self-test
"""

from html.parser import HTMLParser
import os
import re
import sys
from typing import List, Optional, Tuple

HEADING_TAGS = {"h1": 1, "h2": 2, "h3": 3, "h4": 4, "h5": 5, "h6": 6}
ATX_HEADING_RE = re.compile(r"^\s{0,3}(#{1,6})[ \t]+(.*?)[ \t]*#*[ \t]*$")
FENCE_RE = re.compile(r"^\s{0,3}(`{3,}|~{3,})")


def normalize_markdown_heading(text: str) -> str:
    stripped = text.strip()
    if len(stripped) >= 2 and stripped.startswith("`") and stripped.endswith("`"):
        stripped = stripped[1:-1].strip()
    return stripped


def extract_markdown_section(content: str, target_heading: str) -> Optional[str]:
    """Extract Markdown from the matching ATX heading up to the next heading of
    the same or higher level (fewer or equal '#' characters)."""
    wanted = normalize_markdown_heading(target_heading)
    lines = content.splitlines(keepends=True)
    in_fence = False
    fence_char = ""
    fence_len = 0
    captured: List[str] = []
    section_level: Optional[int] = None

    for line in lines:
        fence_match = FENCE_RE.match(line)
        if fence_match:
            marker = fence_match.group(1)
            if not in_fence:
                in_fence = True
                fence_char = marker[0]
                fence_len = len(marker)
            elif marker[0] == fence_char and len(marker) >= fence_len:
                in_fence = False
            if section_level is not None:
                captured.append(line)
            continue

        if not in_fence:
            heading_match = ATX_HEADING_RE.match(line)
            if heading_match:
                level = len(heading_match.group(1))
                title = normalize_markdown_heading(heading_match.group(2))
                if section_level is None:
                    if title == wanted:
                        section_level = level
                        captured.append(line)
                        continue
                else:
                    if level <= section_level:
                        break

        if section_level is not None:
            captured.append(line)

    if section_level is None:
        return None
    return "".join(captured)


class HtmlSectionExtractor(HTMLParser):
    """DOM-aware HTML section extractor (works on single-line minified HTML)."""

    def __init__(self, target_id: str) -> None:
        super().__init__(convert_charrefs=True)
        self.target_id = target_id
        self.capturing = False
        self.done = False
        self.section_level: Optional[int] = None
        self.current_heading_level: Optional[int] = None
        self.current_heading_buf: List[str] = []
        self.chunks: List[str] = []

    def handle_starttag(self, tag: str, attrs: List[Tuple[str, Optional[str]]]) -> None:
        if self.done:
            return
        tag_l = tag.lower()
        attr_map = {k.lower(): v for k, v in attrs}
        elem_id = attr_map.get("id")

        if tag_l in HEADING_TAGS:
            level = HEADING_TAGS[tag_l]
            if self.capturing:
                if self.section_level is not None and level <= self.section_level:
                    self.capturing = False
                    self.done = True
                    return
            else:
                self.current_heading_level = level
                self.current_heading_buf = []
                if elem_id == self.target_id:
                    self.capturing = True
                    self.section_level = level
                    return
        elif (
            not self.capturing
            and self.current_heading_level is not None
            and elem_id == self.target_id
        ):
            # Support anchor tags nested inside headings (e.g. <h4><a id="...">).
            self.capturing = True
            self.section_level = self.current_heading_level
            self.chunks.extend(self.current_heading_buf)
            self.current_heading_buf = []

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() in HEADING_TAGS:
            self.current_heading_level = None
            self.current_heading_buf = []

    def handle_data(self, data: str) -> None:
        if self.done:
            return
        if self.capturing:
            self.chunks.append(data)
        elif self.current_heading_level is not None:
            self.current_heading_buf.append(data)

    def extracted(self) -> Optional[str]:
        if self.section_level is None:
            return None
        return "".join(self.chunks)


def extract_html_section(content: str, target_id: str) -> Optional[str]:
    parser = HtmlSectionExtractor(target_id)
    parser.feed(content)
    parser.close()
    return parser.extracted()


def check_tokens(section: Optional[str], label: str, tokens: List[str]) -> Tuple[bool, str]:
    if section is None:
        return False, f"section not found: {label}"
    missing = [tok for tok in tokens if tok not in section]
    if missing:
        return False, f"section '{label}' missing required token(s): {missing}"
    return True, ""


def run_self_test() -> int:
    repo_root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    html_fixture = os.path.join(repo_root, "tests", "fixtures", "docs", "one-line-sections.html")
    md_fixture = os.path.join(repo_root, "tests", "fixtures", "docs", "sections.md")

    with open(html_fixture, "r", encoding="utf-8") as fh:
        html_content = fh.read()
    assert "\n" not in html_content.strip(), "HTML fixture must be single-line"

    # HTML positive checks: tokens inside target sections succeed.
    claim_html = extract_html_section(html_content, "libra-workspace-claim")
    ok, err = check_tokens(claim_html, "libra-workspace-claim", ["operation_id", "lease_ttl_ms", "600000"])
    if not ok:
        print(f"self-test failed (html claim positive): {err}", file=sys.stderr)
        return 1

    renew_html = extract_html_section(html_content, "libra-workspace-renew")
    ok, err = check_tokens(
        renew_html,
        "libra-workspace-renew",
        ["1 KiB", "LBR-AGENT-027", "operation_id", "workspace_id", "lease_fence", "lease_ttl_ms", "never shortens"],
    )
    if not ok:
        print(f"self-test failed (html renew positive): {err}", file=sys.stderr)
        return 1

    # HTML negative checks: sibling h4 / following higher-level h3 tokens must NOT pass.
    ok, _ = check_tokens(claim_html, "libra-workspace-claim", ["never shortens"])
    if ok:
        print("self-test failed: sibling h4 token leaked into libra-workspace-claim", file=sys.stderr)
        return 1
    ok, _ = check_tokens(renew_html, "libra-workspace-renew", ["OUTSIDE_HIGHER_SECTION_TOKEN"])
    if ok:
        print("self-test failed: following h3 token leaked into libra-workspace-renew", file=sys.stderr)
        return 1
    ok, _ = check_tokens(renew_html, "libra-workspace-renew", ["MISSING_TOKEN_XYZ"])
    if ok:
        print("self-test failed: missing token passed html check", file=sys.stderr)
        return 1

    with open(md_fixture, "r", encoding="utf-8") as fh:
        md_content = fh.read()

    # Markdown positive check:
    renew_md = extract_markdown_section(md_content, "libra_workspace_renew")
    ok, err = check_tokens(
        renew_md,
        "libra_workspace_renew",
        ["1 KiB", "LBR-AGENT-027", "operation_id", "workspace_id", "lease_fence", "lease_ttl_ms", "never shortens"],
    )
    if not ok:
        print(f"self-test failed (markdown renew positive): {err}", file=sys.stderr)
        return 1

    # Markdown negative checks: following ### section token & missing token must fail.
    ok, _ = check_tokens(renew_md, "libra_workspace_renew", ["OUTSIDE_HIGHER_SECTION_TOKEN"])
    if ok:
        print("self-test failed: following ### token leaked into #### section", file=sys.stderr)
        return 1
    ok, _ = check_tokens(renew_md, "libra_workspace_renew", ["600000"])
    if ok:
        print("self-test failed: preceding #### token leaked into libra_workspace_renew", file=sys.stderr)
        return 1
    ok, _ = check_tokens(renew_md, "libra_workspace_renew", ["MISSING_TOKEN_XYZ"])
    if ok:
        print("self-test failed: missing token passed markdown check", file=sys.stderr)
        return 1

    print("doc_section_check.py self-test: PASS")
    return 0


def main(argv: List[str]) -> int:
    if len(argv) == 2 and argv[1] == "--self-test":
        return run_self_test()

    if len(argv) >= 5 and argv[1] == "--markdown":
        heading = argv[2]
        path = argv[3]
        tokens = argv[4:]
        try:
            with open(path, "r", encoding="utf-8") as fh:
                content = fh.read()
        except OSError as exc:
            print(f"error reading '{path}': {exc}", file=sys.stderr)
            return 2
        section = extract_markdown_section(content, heading)
        ok, err = check_tokens(section, f"markdown:{heading}", tokens)
        if not ok:
            print(err, file=sys.stderr)
            return 1
        return 0

    if len(argv) >= 4 and argv[1] == "--id":
        target_id = argv[2]
        rest = argv[3:]
        if len(rest) >= 3 and rest[0] == "--file":
            path = rest[1]
            tokens = rest[2:]
            try:
                with open(path, "r", encoding="utf-8") as fh:
                    content = fh.read()
            except OSError as exc:
                print(f"error reading '{path}': {exc}", file=sys.stderr)
                return 2
        else:
            tokens = rest
            content = sys.stdin.read()
        section = extract_html_section(content, target_id)
        ok, err = check_tokens(section, f"id:{target_id}", tokens)
        if not ok:
            print(err, file=sys.stderr)
            return 1
        return 0

    print(
        "usage:\n"
        "  doc_section_check.py --self-test\n"
        "  doc_section_check.py --markdown <heading-text> <file> <token>...\n"
        "  doc_section_check.py --id <heading-id> [--file <file>] <token>...",
        file=sys.stderr,
    )
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
