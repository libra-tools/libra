"""Static contract for the block-style Actions jobs and shell commands in release.yml."""
from __future__ import annotations

from dataclasses import dataclass
import re
import shlex
from textwrap import dedent

CHANNELS = {
    "stable": frozenset({"storage-sqlite", "keyring"}),
    "beta": frozenset({"storage-sqlite", "storage-redb", "storage-queue", "keyring"}),
}
WINDOWS = "matrix.target.os == 'windows'"
PLATFORMS = {
    "Build Dual-Channel Binaries (Unix)": "matrix.target.os != 'windows'",
    "Build Dual-Channel Binaries (Windows)": WINDOWS,
}


def jobs(text: str) -> dict[str, list[str]]:
    result = {}
    current = None
    inside = False
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            # A continuation into a blank or comment cannot join two commands.
            if current and result[current] and result[current][-1].endswith(("\\", "`")):
                result[current].append("          #")
            continue
        if not line.startswith(" "):
            inside = bool(re.fullmatch(r"jobs:\s*(?:#.*)?", line))
            current = None
        elif inside:
            header = re.fullmatch(r"  ([\w-]+):\s*(?:#.*)?", line)
            if header:
                current = header[1]
                result.setdefault(current, [])
            elif current:
                result[current].append(line)
    return result


def fields(lines: list[str], indent: int, *, case_sensitive: bool = False) -> dict[str, str]:
    """Only direct mapping keys count. Keep nested inputs and script data separate."""
    result = {}
    for index, line in enumerate(lines):
        match = re.fullmatch(" " * indent + r"""(['"]?)([\w-]+)\1[ \t]*:(?:\s+(.*))?""", line)
        if not match:
            if re.match(" " * indent + r"\S", line):
                result["<unsupported key>"] = line
            continue
        key, value = match[2], match[3] or ""
        if not case_sensitive:
            key = key.lower()
        value = re.split(r"\s+#", value, 1)[0].strip()
        if indent == 8 and key == "run" and value.startswith(("|", ">")):
            block = []
            for child in lines[index + 1:]:
                if not child.startswith(" " * (indent + 1)):
                    break
                block.append(child)
            # Folded YAML changes statement boundaries.
            value = "\n".join(block) if value in ("|", "|-", "|+") else "<unsupported block>\n" + "\n".join(block)
        elif (index + 1 < len(lines) and lines[index + 1].startswith(" " * (indent + 1))
              and (value or indent == 10 or key not in {
                  "env", "with", "steps", "permissions", "strategy", "needs",
              })):
            # Never approve just the first line of a plain, folded or literal scalar.
            result["<unsupported key>"] = line
            value = "<unsupported continuation>"
        elif len(value) >= 2 and value[0] in "\"'" and value[-1] == value[0]:
            value = value[1:-1]
        result[key] = "<duplicate>" if key in result else value
    return result


def valid_fields(mapping: dict[str, str]) -> bool:
    return "<unsupported key>" not in mapping and "<duplicate>" not in mapping.values()


def active(mapping: dict[str, str], condition: str = "") -> bool:
    return (valid_fields(mapping)
            and mapping.get("continue-on-error", "false").lower() == "false"
            and mapping.get("if", None) == (condition or None))


@dataclass
class Step:
    keys: dict[str, str]
    inputs: dict[str, str]
    env: dict[str, str]

    @property
    def name(self) -> str:
        return self.keys.get("name", "")

    @property
    def run(self) -> str:
        return self.keys.get("run", "")


def steps(lines: list[str]) -> list[Step]:
    blocks = []
    inside = False
    for line in lines:
        if re.match(r"^    \S", line):
            inside = line.strip() == "steps:"
        elif inside and re.match(r"^      -(?:\s|$)", line):
            blocks.append(["        " + line[8:]] if line[8:].strip() else [])
        elif inside and blocks:
            blocks[-1].append(line)
    result = []
    for block in blocks:
        nested = {"with:": [], "env:": []}
        section = None
        for line in block:
            if re.match(r"^        \S", line):
                section = nested.get(line.strip())
            elif section is not None:
                section.append(line)
        result.append(Step(fields(block, 8), fields(nested["with:"], 10), fields(nested["env:"], 10, case_sensitive=True)))
    return result


def required_step(items: list[Step], name: str, condition: str = ""):
    matches = [step for step in items if step.name == name]
    if (len(matches) == 1 and "working-directory" not in matches[0].keys
            and valid_fields(matches[0].env) and valid_fields(matches[0].inputs)
            and active(matches[0].keys, condition)):
        return matches[0]
    return None


def artifact_ok(items: list[Step], channel: str, action: str) -> bool:
    suffix = " artifact" if action == "upload" else ""
    step = required_step(items, f"{action.title()} {channel} release candidate{suffix}")
    name = f"release-candidate-{channel}-" + "${{ matrix.target.os }}-${{ matrix.target.arch }}"
    return bool(step and set(step.keys) <= {"name", "uses", "with", "continue-on-error"}
                and active(step.inputs)
                and re.fullmatch(f"actions/{action}-artifact@" + r"\S+", step.keys.get("uses", ""))
                and step.inputs.get("name") == name and step.inputs.get("path") == f"build-{channel}")


def join_continuations(text: str) -> str:
    return re.sub(r"(?<!\\)[\\`][ \t]*\r?\n", " ", text)


# Preserve quotes until after finding command boundaries, including quoted separators.
_PART = re.compile(r"""'(?:[^']*)'|"(?:\\.|[^"\\])*"|\\.|#.*|[;|&()]|[^'"\\#;|&()]+|.""")
_PREFIX = re.compile(r"^[A-Za-z_]\w*=")


def cargo_commands(script: str):
    """Yield (subcommand, argv) from run scripts, including PowerShell (& cargo ...)."""
    for line in join_continuations(script).splitlines():
        parts = []
        for match in _PART.finditer(line + ";"):
            part = match[0]
            if part[0] not in "#;|&()":
                parts.append(part)
                continue
            segment = "".join(parts).strip()
            parts.clear()
            if "cargo" not in segment:
                continue
            try:
                words = shell_words(segment)
            except ValueError:
                # Malformed quoting cannot establish a valid build.
                words = segment.split() + ["$unresolved"]
            while words and (words[0] in ("env", "sudo", "then", "do", "{", "if", "elif", "while", "!", "else") or _PREFIX.match(words[0])):
                words.pop(0)
            if not words or words.pop(0) != "cargo":
                continue
            if words and words[0].startswith("+"):
                words.pop(0)
            if words:
                yield words[0], words[1:]


def option_values(tokens: list[str], *flags: str) -> list[str]:
    values = []
    for i, token in enumerate(tokens):
        if token in flags:
            values.append(tokens[i + 1] if i + 1 < len(tokens) else "")
        elif token.partition("=")[0] in flags:
            values.append(token.partition("=")[2])
        elif "-F" in flags and token.startswith("-F"):
            values.append(token[2:].lstrip("="))
    return values


def feature_flags(tokens: list[str]) -> tuple[list[str], list[str]]:
    values = option_values(tokens, "--features", "-F")
    reasons, features = [], []
    if not values:
        reasons.append("no explicit --features list")
    for value in values:
        names = re.findall(r"[^,\s]+", value.strip("\"'"))
        if "$" in value:
            reasons.append(f"unresolved features {value!r}")
        elif not names:
            reasons.append("--features list is empty")
        else:
            features.extend(names)
    return reasons, features


def build_errors(args: list[str], features: set[str]) -> list[str]:
    errors = []
    for flag in ("--locked", "--release", "--no-default-features"):
        if flag not in args:
            errors.append(f"missing {flag}")
    if option_values(args, "--target") != [TARGET]:
        errors.append("expected exactly --target " + TARGET)
    if option_values(args, "--profile"):
        errors.append("explicit --profile is forbidden")
    if option_values(args, "--bin") != ["libra"]:
        errors.append("expected --bin libra")
    for feature in sorted(features - CHANNELS["beta"]):
        errors.append(f"unapproved feature {feature!r} outside the approved set")
    if "--" in args or "$" in " ".join(args).replace("${{ matrix.target.rust }}", ""):
        errors.append("unresolved or trailing build arguments")
    return errors


# Both jobs must expand to exactly these legs. Keep the accepted flow-map
# syntax narrow so extra axes, include/exclude and repeated keys fail closed.
TARGET_ROWS = {
    "- { rust: x86_64-unknown-linux-gnu, os: linux, arch: amd64, runner: ubuntu-latest }",
    "- { rust: aarch64-unknown-linux-gnu, os: linux, arch: arm64, runner: ubuntu-24.04-arm }",
    "- { rust: aarch64-apple-darwin, os: darwin, arch: arm64, runner: macos-latest }",
    "- { rust: x86_64-pc-windows-msvc, os: windows, arch: amd64, runner: windows-latest, toolchain: nightly }",
}


def approved_matrix(lines: list[str], runner: str) -> bool:
    mapping = fields(lines, 4)
    if not active(mapping) or mapping.get("runs-on") != runner or mapping.get("strategy") != "":
        return False
    if "    strategy:" not in lines:
        return False
    strategy = []
    for line in lines[lines.index("    strategy:") + 1:]:
        if not line.startswith("     "):
            break
        strategy.append(line.partition("#")[0].rstrip())
    return (strategy[:4] == ["      fail-fast: true", "      matrix:",
                             "        component: [libra]", "        target:"]
            and len(strategy[4:]) == len(TARGET_ROWS)
            and set(strategy[4:]) == {"          " + row for row in TARGET_ROWS})


BROKER = "Upload dual-channel release objects via the credential broker"
RESTORE_SCRIPT = r"""
set -euo pipefail
find build-stable build-beta -type f ! -name '*.sha256' ! -name '*.size' -exec chmod +x {} +
"""

# The broker embeds multiline jq strings. Compare the whole literal script
# including its helper, argument bindings and unconditional final calls.
BROKER_SCRIPT = r"""
set -euo pipefail
upload_channel_dir() {
  local channel="$1"
  local build_dir="$2"
  local key_prefix="$3"
  local objects body response oidc_jwt code attempt
  objects="$(cd "$build_dir" && for f in *; do
    case "$f" in
      *.sha256|*.size) sha="$( (sha256sum "$f" 2>/dev/null || shasum -a 256 "$f") | awk '{print $1}')" ;;
      *) sha="$(cat "$f.sha256")" ;;
    esac
    [[ "$f" == *.size ]] && continue
    jq -n --arg key "${key_prefix}/$f" \
      --arg sha "$sha" --argjson size "$(wc -c < "$f" | tr -d '[:space:]')" \
      '{object_key: $key, sha256: $sha, size: $size}'
  done | jq -s '.')"
  body="$(jq -n --arg channel "$channel" --arg tag "$GITHUB_REF_NAME" \
    --arg run_id "${GITHUB_RUN_ID}" --arg run_attempt "${GITHUB_RUN_ATTEMPT}" \
    --arg workflow_sha "${GITHUB_WORKFLOW_SHA}" --arg commit_sha "${GITHUB_SHA}" \
    --argjson objects "$objects" \
    '{channel: $channel, tag: $tag, run_id: $run_id, run_attempt: $run_attempt,
      workflow_sha: $workflow_sha, commit_sha: $commit_sha, objects: $objects}')"
  response=""
  for attempt in 1 2 3; do
    oidc_jwt="$(curl -fsSL "${ACTIONS_ID_TOKEN_REQUEST_URL}&audience=libra-release-upload" \
      -H "Authorization: Bearer ${ACTIONS_ID_TOKEN_REQUEST_TOKEN}" | jq -r .value)"
    [ -n "$oidc_jwt" ] && [ "$oidc_jwt" != "null" ]
    code="$(curl -sS -o "credential-response-${channel}.json" -w '%{http_code}' \
      -X POST "${LIBRA_RELEASE_API_BASE}/api/internal/release/upload-credential" \
      -H "Authorization: Bearer ${oidc_jwt}" -H "Content-Type: application/json" \
      --data-binary "$body")" || code=000
    case "$code" in
      2??) response="$(cat "credential-response-${channel}.json")"; break ;;
      5??|000)
        echo "::warning::credential broker (${channel}) returned HTTP ${code} (attempt ${attempt}/3)"
        cat "credential-response-${channel}.json" 2>/dev/null || true
        [ "$attempt" -lt 3 ] && sleep $((attempt * 15)) ;;
      *)
        echo "::error::credential broker (${channel}) rejected the request with HTTP ${code}"
        cat "credential-response-${channel}.json" 2>/dev/null || true
        exit 1 ;;
    esac
  done
  [ -n "$response" ] || { echo "::error::credential broker (${channel}) unavailable after 3 attempts"; exit 1; }
  echo "$response" | jq -c '.objects[]' | while read -r entry; do
    key="$(echo "$entry" | jq -r '.object_key')"
    url="$(echo "$entry" | jq -r '.url')"
    checksum="$(echo "$entry" | jq -r '.headers["x-amz-checksum-sha256"]')"
    file="${build_dir}/$(basename "$key")"
    code="$(curl -sS -o /tmp/put-response -w '%{http_code}' -X PUT "$url" \
      -H "If-None-Match: *" -H "x-amz-checksum-sha256: ${checksum}" \
      -T "$file")"
    if [ "$code" = "412" ]; then
      echo "::error::object ${key} already exists (immutable release prefix); publish a NEW tag instead of re-running"
      exit 1
    fi
    if [ "$code" != "200" ]; then
      echo "::error::upload of ${key} failed with HTTP ${code}"
      cat /tmp/put-response || true
      exit 1
    fi
    echo "uploaded ${key}"
  done
}
upload_channel_dir "stable" "build-stable" "libra/releases/${GITHUB_REF_NAME}"
upload_channel_dir "beta" "build-beta" "libra/releases/beta/${GITHUB_REF_NAME}"
"""


def handoff_errors(candidates: list[Step], uploads: list[Step]) -> list[str]:
    errors = []
    collection = [*PLATFORMS, *(f"Upload {channel} release candidate artifact" for channel in CHANNELS)]
    if [step.name for step in candidates[-len(collection):]] != collection:
        errors.append("release.yml: platform builds must lead directly to stable and beta artifact collection")
    publication = [*(f"Download {channel} release candidate" for channel in CHANNELS),
                   "Restore executable bits", "Verify release candidates", "Verify Windows suffixless object", BROKER]
    if [step.name for step in uploads[:len(publication)]] != publication:
        errors.append("release.yml: expected uninterrupted candidate downloads, restoration, verification and publication")
    for channel in CHANNELS:
        if not artifact_ok(uploads, channel, "download"):
            errors.append(f"release.yml: missing active {channel} candidate download into build-{channel}")
    for name, condition in (("Verify release candidates", ""), ("Verify Windows suffixless object", WINDOWS)):
        if not required_step(uploads, name, condition):
            errors.append(f"release.yml: missing or gated {name}")
    for name, expected in (("Restore executable bits", RESTORE_SCRIPT), (BROKER, BROKER_SCRIPT)):
        step = required_step(uploads, name)
        env = {"GITHUB_REF_NAME": "${{ github.ref_name }}"} if name == BROKER else {}
        if (not step or step.keys.get("shell") != "bash" or step.env != env
                or dedent(step.run) != expected.strip()):
            errors.append(f"release.yml: expected unconditional approved script for {name}")
    return errors


def audit_release_workflow(release: str) -> list[str]:
    failures = []
    if not re.search(r"tags:\s*\n\s*-\s*['\"]?v\*", release):
        failures.append("release workflow is not triggered by v* tags")
    workflow = jobs(release)
    regression = workflow.get("windows-regression-test", [])
    if not active(fields(regression, 4)) or not required_step(steps(regression), "Run Windows pinned-workdir regression test"):
        failures.append("release.yml: missing or gated Windows pinned-workdir regression test")
    build = workflow.get("build-candidates", [])
    if not build or not active(fields(build, 4)):
        failures.append("release.yml: missing or gated build-candidates job")
    candidates = steps(build)
    upload = workflow.get("build-and-upload", [])
    for job, lines, runner in (("build-candidates", build, "${{ matrix.target.runner }}"),
                               ("build-and-upload", upload, "ubuntu-latest")):
        if not approved_matrix(lines, runner):
            failures.append(f"release.yml: {job} must use the approved runner and four unique matrix legs")
    failures.extend(handoff_errors(candidates, steps(upload)))
    for channel in CHANNELS:
        if not artifact_ok(candidates, channel, "upload"):
            failures.append(f"release.yml: missing active {channel} candidate upload from build-{channel}")
    for name, condition in PLATFORMS.items():
        if not required_step(candidates, name, condition):
            failures.append(f"release.yml: missing or gated {name}")
    for job, lines in workflow.items():
        privileged = re.search(r"^      id-token:\s*['\"]?write\b", "\n".join(lines), re.M)
        for step in candidates if job == "build-candidates" else steps(lines):
            platform = job == "build-candidates" and step.name in PLATFORMS
            if platform:
                failures.extend(f"release.yml: {step.name} {error}" for error in platform_errors(step))
            found = set()
            for sub, args in cargo_commands(step.run):
                where = f"release.yml: {job} {step.name} cargo {sub}"
                errors, features = feature_flags(args)
                if "test-upgrade" in features or "--all-features" in args:
                    failures.append(f"{where} builds with " + ("test-upgrade" if "test-upgrade" in features else "--all-features"))
                if sub in ("test", "nextest") and job in ("build-candidates", "build-and-upload"):
                    failures.append(f"{where} runs cargo tests")
                if job == "build-candidates" and (not platform or sub != "build"):
                    failures.append(f"{where} is not an approved build command")
                if sub not in ("build", "rustc"):
                    continue
                if privileged:
                    errors.append("runs with id-token: write")
                if not platform or sub != "build":
                    errors.append("outside approved platform build recipes")
                errors.extend(build_errors(args, set(features)))
                dirs = option_values(args, "--target-dir")
                for channel, required in CHANNELS.items():
                    if dirs == ["target-" + channel] and set(features) == required:
                        found.add(channel)
                        break
                else:
                    errors.append(f"wrong channel target-dir or features: {dirs}, {features}")
                failures.extend(f"{where} {error}" for error in errors)
            if platform:
                for channel in sorted(CHANNELS.keys() - found):
                    failures.append(f"release.yml: {step.name} missing {channel} build")
    return failures


TARGET = "${{ matrix.target.rust }}"
COMPONENT = "${{ matrix.component }}"


def shell_words(line: str) -> list[str]:
    # Actions interpolates the target as a single word before shell parsing.
    marker = "\0"
    if marker in line:
        raise ValueError("invalid shell word")
    return [word.replace(marker, TARGET) for word in shlex.split(line.replace(TARGET, marker))]


def statements(script: str, *, windows: bool = False) -> list[str]:
    """Normalize only explicit continuations and unquoted comments in our dialect."""
    escape = "`" if windows else "\\"
    result = []
    pending = ""
    for raw in script.splitlines():
        quote = ""
        escaped = False
        for i, char in enumerate(raw):
            if escaped:
                escaped = False
            elif char == escape and quote != "'":
                escaped = True
            elif quote:
                if char == quote:
                    quote = ""
            elif char in "'\"":
                quote = char
            elif char == "#" and (not i or raw[i - 1].isspace()):
                raw = raw[:i]
                break
        if quote:
            return ["<unsupported multiline string>"]
        if escaped:
            if len(raw) < 2 or not raw[-2].isspace():
                return ["<unsupported mid-word continuation>"]
            pending += raw[:-1].strip() + " "
            continue
        line = (pending + raw.strip()).strip()
        pending = ""
        if line:
            result.append(line)
    if pending:
        result.append("<unfinished continuation>")
    return result


def build_statement(line: str, channel: str, windows: bool) -> bool:
    """Parse a single simple command. Operators and expansions are never argv."""
    prefix = r"(?:&\s+)?" if windows else r"""(?:[A-Za-z_]\w*=(?:"[\w .:/=+-]*"|'[\w .:/=+-]*'|[\w./:+-]*)\s+)*"""
    match = re.fullmatch(prefix + r"cargo\s+(?:\+[\w.-]+\s+)?build\s+(.+)", line)
    if not match or re.search(r"""[^\w\s.,'"/=+-]""", match[1].replace(TARGET, "")):
        return False
    try:
        args = shell_words(match[1])
    except ValueError:
        return False
    errors, features = feature_flags(args)
    if (errors or set(features) != CHANNELS[channel] or build_errors(args, set(features))
            or option_values(args, "--target-dir") != ["target-" + channel]):
        return False
    # Consume all arguments so a second invocation or a Cargo mode such as
    # --build-plan cannot hide among the required options.
    tokens = iter(args)
    for token in tokens:
        if token in ("--locked", "--release", "--no-default-features"):
            continue
        if token.startswith("-F") and len(token) > 2:
            continue
        flag, sep, value = token.partition("=")
        if flag not in ("--bin", "--target", "--target-dir", "--features", "-F"):
            return False
        if not (value if sep else next(tokens, "")):
            return False
    return True


# Closed grammar for the fixed, nested blocks. Match their full statement
# sequences (including every opening and closing delimiter) so no extra
# branch, early exit, redefinition or ignored error can change reachability.

UNIX_SETUP = r"""
set -euo pipefail
BINARY_NAME="${{ matrix.component }}-${{ matrix.target.os }}-${{ matrix.target.arch }}"
if [[ "${{ matrix.target.rust }}" == "x86_64-unknown-linux-gnu" ]]; then
  expected_cflags="-march=x86-64 -mtune=generic"
  if [[ "${CFLAGS_x86_64_unknown_linux_gnu:-}" != "$expected_cflags" ]]; then
    echo "::error::CFLAGS_x86_64_unknown_linux_gnu must equal '${expected_cflags}' for x86_64-unknown-linux-gnu (got '${CFLAGS_x86_64_unknown_linux_gnu:-<unset>}'). Restore CFLAGS_x86_64_unknown_linux_gnu in Build Dual-Channel Binaries (Unix) to preserve baseline x86-64 C compatibility." >&2
    exit 1
  fi
fi
echo "Building stable (SQLite) and beta (Redb+SQLite) $BINARY_NAME for target ${{ matrix.target.rust }}..."
"""

UNIX_STAGE = r"""
mkdir -p build-stable build-beta
stage_unix_binary() {
  local src="$1"
  local out_dir="$2"
  local name="$3"
  cp "$src" "${out_dir}/${name}"
  chmod +x "${out_dir}/${name}"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${out_dir}/${name}" | awk '{print $1}' > "${out_dir}/${name}.sha256"
  else
    shasum -a 256 "${out_dir}/${name}" | awk '{print $1}' > "${out_dir}/${name}.sha256"
  fi
  wc -c < "${out_dir}/${name}" | tr -d '[:space:]' > "${out_dir}/${name}.size"
  echo "Built ${out_dir}/${name}"
}
"""

WINDOWS_SETUP = r"""
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$binaryName = "libra-windows-amd64"
Write-Output "Building stable (SQLite) and beta (Redb+SQLite) $binaryName for target ${{ matrix.target.rust }}..."
$env:RUSTFLAGS = "-C strip=symbols -C link-args=/STACK:0x1000000"
"""

WINDOWS_MANIFEST = r"""
$mtExe = (Get-Command mt.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1)
if (-not $mtExe) {
  $mtExe = Get-ChildItem -Path "${env:ProgramFiles(x86)}\Windows Kits\10\bin" -Filter "mt.exe" -Recurse -ErrorAction SilentlyContinue |
    Where-Object { $_.DirectoryName -match '\\x64$' } |
    Sort-Object FullName -Descending |
    Select-Object -ExpandProperty FullName -First 1
}
if (-not $mtExe) {
  throw "Windows SDK mt.exe not found; cannot embed unified PE manifest"
}
$manifestPath = (Resolve-Path "packaging\windows\libra.exe.manifest").Path
function Embed-UnifiedManifest {
  param([string]$BinaryPath)
  $exePath = (Resolve-Path $BinaryPath).Path
  Write-Output "Embedding unified manifest $manifestPath into $exePath via $mtExe..."
  & $mtExe -nologo -manifest $manifestPath "-outputresource:$exePath;#1"
  if ($LASTEXITCODE -ne 0) { throw "mt.exe failed to embed manifest into $exePath (exit $LASTEXITCODE)" }
  $verifyOut = "$exePath.embedded.manifest"
  & $mtExe -nologo "-inputresource:$exePath;#1" "-out:$verifyOut"
  if ($LASTEXITCODE -ne 0) { throw "mt.exe failed to verify embedded manifest in $exePath (exit $LASTEXITCODE)" }
  $embeddedXml = Get-Content -Raw -Path $verifyOut
  Remove-Item -Force -ErrorAction SilentlyContinue $verifyOut
  foreach ($needle in @("longPathAware", "activeCodePage", "PerMonitorV2", "SegmentHeap", "Microsoft.Windows.Common-Controls")) {
    if ($embeddedXml -notmatch [regex]::Escape($needle)) {
      throw "Embedded manifest in $exePath is missing expected marker '$needle'"
    }
  }
}
"""

WINDOWS_STAGE = r"""
New-Item -ItemType Directory -Force -Path "build-stable" | Out-Null
New-Item -ItemType Directory -Force -Path "build-beta" | Out-Null
function Stage-WindowsBinary {
  param([string]$SourceBinary, [string]$OutDir, [string]$OutName)
  $sourceHash = (Get-FileHash -Algorithm SHA256 $SourceBinary).Hash.ToLowerInvariant()
  Copy-Item $SourceBinary "$OutDir\$OutName.exe"
  Copy-Item "$OutDir\$OutName.exe" "$OutDir\$OutName"
  $exeHash = (Get-FileHash -Algorithm SHA256 "$OutDir\$OutName.exe").Hash.ToLowerInvariant()
  $suffixlessHash = (Get-FileHash -Algorithm SHA256 "$OutDir\$OutName").Hash.ToLowerInvariant()
  if ($sourceHash -ne $exeHash -or $sourceHash -ne $suffixlessHash) {
    throw "Windows release copies for $OutDir\$OutName do not match the built executable"
  }
  Set-Content -NoNewline -Path "$OutDir\$OutName.sha256" -Value $exeHash
  Set-Content -NoNewline -Path "$OutDir\$OutName.exe.sha256" -Value $exeHash
  Set-Content -NoNewline -Path "$OutDir\$OutName.exe.size" -Value ((Get-Item "$OutDir\$OutName.exe").Length)
  Set-Content -NoNewline -Path "$OutDir\$OutName.size" -Value ((Get-Item "$OutDir\$OutName").Length)
  Write-Output "Built $OutDir\$OutName"
}
"""


def platform_errors(step: Step) -> list[str]:
    windows = PLATFORMS[step.name] == WINDOWS
    if step.env.get("LIBRA_OFFICIAL_RELEASE_BUILD") != "1":
        return ['expected exactly one LIBRA_OFFICIAL_RELEASE_BUILD: "1" in step env']
    if step.keys.get("shell") != ("pwsh" if windows else "bash"):
        return ["unexpected shell"]
    lines = statements(step.run, windows=windows)

    def consume(block: str) -> bool:
        expected = statements(block, windows=windows)
        if lines[:len(expected)] != expected:
            return False
        del lines[:len(expected)]
        return True

    if not consume(WINDOWS_SETUP if windows else UNIX_SETUP):
        return ["expected unconditional fail-fast setup"]
    sep = "\\" if windows else "/"
    sources = {channel: sep.join(["target-" + channel, TARGET, "release", COMPONENT])
               + (".exe" if windows else "") for channel in CHANNELS}
    cleanup = ('Remove-Item -Force -ErrorAction SilentlyContinue ' if windows else 'rm -f ')
    cleanup += (", " if windows else " ").join(f'"{path}"' for path in sources.values())
    if not consume(cleanup):
        return ["expected cleanup of both cached executables before building"]
    for channel in CHANNELS:
        if not lines or not build_statement(lines.pop(0), channel, windows):
            return [f"expected unconditional {channel} release build for {TARGET}"]
        if windows and not consume('if ($LASTEXITCODE -ne 0) { throw "' + channel
                                   + ' cargo build failed with exit code $LASTEXITCODE" }'):
            return [f"missing immediate {channel} build failure guard"]
    if windows:
        if not consume(WINDOWS_MANIFEST):
            return ["invalid manifest embedding or verification helper"]
        for path in sources.values():
            if not consume(f'Embed-UnifiedManifest -BinaryPath "{path}"'):
                return [f"expected manifest embedding for {path}"]
    if not consume(WINDOWS_STAGE if windows else UNIX_STAGE):
        return ["invalid staging helper or sidecar generation"]
    for channel, path in sources.items():
        if windows:
            valid = consume(f'Stage-WindowsBinary -SourceBinary "{path}" -OutDir "build-{channel}" -OutName $binaryName')
        else:
            try:
                line = lines.pop(0) if lines else ""
                valid = bool(line.endswith(' "$BINARY_NAME"') and shell_words(line) ==
                             ["stage_unix_binary", path, "build-" + channel, "$BINARY_NAME"])
            except ValueError:
                valid = False
        if not valid:
            return [f"expected unconditional staging of {path} into build-{channel}"]
    return ["unexpected statements after staging"] if lines else []
