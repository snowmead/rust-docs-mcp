#!/usr/bin/env bash
set -euo pipefail

REPO_SLUG="snowmead/rust-docs-mcp"
REPO_URL="https://github.com/${REPO_SLUG}.git"
INSTALL_DIR="${HOME}/.local/bin"
CLAUDE_SETTINGS="${HOME}/.claude/settings.json"
RELEASE_URL="${RUST_DOCS_MCP_RELEASE_URL:-}"
VERSION="latest"
RESOLVED_TAG=""
DOWNLOAD_BASE=""
DRY_RUN=0
TEMP_DIR=""
STAGED_FILES=()
PREV_BINARY_BACKUP=""
PREV_BINARY_DEST=""

cleanup() {
    if [[ -n "${PREV_BINARY_BACKUP}" && -f "${PREV_BINARY_BACKUP}" && -n "${PREV_BINARY_DEST}" ]]; then
        mv -f "${PREV_BINARY_BACKUP}" "${PREV_BINARY_DEST}" || true
    fi
    if [[ "${#STAGED_FILES[@]}" -gt 0 ]]; then
        rm -f "${STAGED_FILES[@]}"
    fi
    if [[ -n "${TEMP_DIR}" && -d "${TEMP_DIR}" ]]; then
        rm -rf "${TEMP_DIR}"
    fi
}
trap cleanup EXIT

info() { printf '[INFO] %s\n' "$1"; }
warn() { printf '[WARN] %s\n' "$1" >&2; }
error() { printf '[ERROR] %s\n' "$1" >&2; exit 1; }

command_exists() {
    command -v "$1" >/dev/null 2>&1
}

usage() {
    cat <<EOF
rust-docs-mcp installer

Usage: $0 [OPTIONS]

Options:
  --install-dir DIR        Install directory (default: ~/.local/bin)
  --version TAG            Release tag to install (default: latest)
  --claude-settings PATH   Claude Code settings.json path (default: ~/.claude/settings.json)
  --release-url URL        Override release base URL (for mirrors or local testing)
  --dry-run                Show planned install and allow-list changes without modifying files
  --help, -h               Show this help
EOF
}

is_windows_shell() {
    case "$(uname -s)" in
        MINGW*|MSYS*|CYGWIN*) return 0 ;;
        *) return 1 ;;
    esac
}

bin_name() {
    if is_windows_shell; then
        printf 'rust-docs-mcp.exe'
    else
        printf 'rust-docs-mcp'
    fi
}

is_musl_linux() {
    if [[ -f /etc/alpine-release ]]; then
        return 0
    fi
    if compgen -G "/lib/ld-musl-*" >/dev/null 2>&1 || compgen -G "/usr/lib/ld-musl-*" >/dev/null 2>&1; then
        return 0
    fi
    if command_exists ldd && ldd --version 2>&1 | grep -qi musl; then
        return 0
    fi
    return 1
}

detect_asset() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}:${arch}" in
        Darwin:arm64|Darwin:aarch64)
            printf 'rust-docs-mcp-aarch64-apple-darwin'
            ;;
        Darwin:x86_64)
            printf 'rust-docs-mcp-x86_64-apple-darwin'
            ;;
        Linux:x86_64|Linux:amd64)
            if is_musl_linux; then
                return 1
            fi
            printf 'rust-docs-mcp-x86_64-unknown-linux-gnu'
            ;;
        Linux:aarch64|Linux:arm64)
            if is_musl_linux; then
                return 1
            fi
            printf 'rust-docs-mcp-aarch64-unknown-linux-gnu'
            ;;
        MINGW*:x86_64|MINGW*:amd64|MSYS*:x86_64|MSYS*:amd64|CYGWIN*:x86_64|CYGWIN*:amd64)
            printf 'rust-docs-mcp-x86_64-pc-windows-msvc.exe'
            ;;
        *)
            return 1
            ;;
    esac
}

validate_version_tag() {
    local tag="$1"
    if [[ ! "${tag}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
        error "Invalid version tag '${tag}'; expected vMAJOR.MINOR.PATCH[-PRERELEASE]"
    fi
}

validate_release_url() {
    local url="$1"
    case "${url}" in
        https://*)
            return 0
            ;;
        file://*)
            return 0
            ;;
        http://127.0.0.1:*|http://localhost:*)
            if [[ "${RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP:-0}" == "1" ]]; then
                return 0
            fi
            error "Refusing non-HTTPS release URL: ${url} (https:// is required)"
            ;;
        *)
            error "Refusing non-HTTPS release URL: ${url} (https:// is required)"
            ;;
    esac
}

curl_proto_args() {
    local url="$1"
    if [[ "${RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP:-0}" == "1" ]] && [[ "${url}" == http://127.0.0.1:* || "${url}" == http://localhost:* ]]; then
        printf '%s\n' "--proto" "=http,https"
    else
        printf '%s\n' "--proto" "=https" "--tlsv1.2"
    fi
}

# Resolves a /releases/latest URL without following redirects, returning the tag.
# Returns: 0 on success (prints tag), 2 if 404/no release, 1 on other errors.
resolve_latest_tag() {
    local latest_url="$1"
    local -a proto_args=()
    while IFS= read -r arg; do
        proto_args+=("${arg}")
    done < <(curl_proto_args "${latest_url}")

    local headers status location
    headers="$(mktemp "${TEMP_DIR}/latest-headers.XXXXXX")"
    if ! status="$(curl "${proto_args[@]}" -sS -D "${headers}" -o /dev/null -w '%{http_code}' "${latest_url}")"; then
        return 1
    fi
    if [[ "${status}" == "404" ]]; then
        return 2
    fi
    case "${status}" in
        301|302|303|307|308) ;;
        *)
            warn "Expected redirect from ${latest_url}, got HTTP ${status}"
            return 1
            ;;
    esac
    location="$(awk '{
        line = $0
        sub(/\r$/, "", line)
        if (tolower(line) ~ /^location:[[:space:]]*/) {
            sub(/^[^:]*:[[:space:]]*/, "", line)
            print line
            exit
        }
    }' "${headers}")"
    location="${location%%\?*}"
    location="${location%%#*}"
    location="${location%/}"
    if [[ "${location}" != */tag/* ]]; then
        return 2
    fi
    local tag="${location##*/tag/}"
    validate_version_tag "${tag}"
    printf '%s' "${tag}"
    return 0
}

release_base_url() {
    if [[ -n "${RELEASE_URL}" ]]; then
        local trimmed="${RELEASE_URL%/}"
        if [[ "${trimmed}" == */releases ]]; then
            if [[ "${VERSION}" == "latest" ]]; then
                printf '%s/latest/download' "${trimmed}"
            else
                printf '%s/download/%s' "${trimmed}" "${VERSION}"
            fi
        else
            printf '%s' "${trimmed}"
        fi
    elif [[ "${VERSION}" == "latest" ]]; then
        printf 'https://github.com/%s/releases/latest/download' "${REPO_SLUG}"
    else
        printf 'https://github.com/%s/releases/download/%s' "${REPO_SLUG}" "${VERSION}"
    fi
}

# Resolves DOWNLOAD_BASE and RESOLVED_TAG once (resolving /releases/latest without redirect follow).
# Returns 0 on success, 2 if no release exists, 1 on other errors.
resolve_download_base() {
    RESOLVED_TAG=""
    DOWNLOAD_BASE=""
    local root=""
    if [[ -z "${RELEASE_URL}" ]]; then
        root="https://github.com/${REPO_SLUG}/releases"
    else
        local trimmed="${RELEASE_URL%/}"
        if [[ "${trimmed}" == */releases ]]; then
            root="${trimmed}"
        elif [[ "${trimmed}" == */releases/latest ]]; then
            root="${trimmed%/latest}"
        else
            DOWNLOAD_BASE="${trimmed}"
            if [[ "${VERSION}" != "latest" ]]; then
                RESOLVED_TAG="${VERSION}"
            fi
            return 0
        fi
    fi

    if [[ "${VERSION}" == "latest" ]]; then
        local tag rc=0
        tag="$(resolve_latest_tag "${root}/latest")" || rc=$?
        if [[ "${rc}" -ne 0 ]]; then
            return "${rc}"
        fi
        RESOLVED_TAG="${tag}"
        DOWNLOAD_BASE="${root}/download/${tag}"
    else
        RESOLVED_TAG="${VERSION}"
        DOWNLOAD_BASE="${root}/download/${VERSION}"
    fi
}

compute_sha256() {
    local file="$1"
    if command_exists sha256sum; then
        sha256sum "${file}" | awk '{print tolower($1)}'
    elif command_exists shasum; then
        shasum -a 256 "${file}" | awk '{print tolower($1)}'
    elif command_exists openssl; then
        openssl dgst -sha256 "${file}" | awk '{print tolower($NF)}'
    else
        error "No SHA-256 tool found (need sha256sum, shasum, or openssl)"
    fi
}

lookup_expected_sha256() {
    local sums_file="$1"
    local asset="$2"
    awk -v target="${asset}" '
        NF >= 2 {
            digest = tolower($1)
            name = $2
            sub(/^\*/, "", name)
            sub(/^\.\//, "", name)
            if (name == target && length(digest) == 64 && digest !~ /[^0-9a-f]/) {
                print digest
                exit 0
            }
        }
    ' "${sums_file}"
}

# Downloads url to dest. Returns:
#   0 on success (prints effective URL to stdout)
#   2 when the asset does not exist (HTTP 404 or missing local file)
#   1 on other download failures
fetch_url() {
    local url="$1"
    local dest="$2"
    if [[ "${url}" == file://* ]]; then
        local local_path="${url#file://}"
        if [[ ! -f "${local_path}" ]]; then
            return 2
        fi
        cp "${local_path}" "${dest}" || return 1
        printf '%s' "${url}"
        return 0
    fi

    local -a proto_args=()
    while IFS= read -r arg; do
        proto_args+=("${arg}")
    done < <(curl_proto_args "${url}")

    local http_code
    if ! http_code="$(curl "${proto_args[@]}" -sSL -w '%{http_code}' -o "${dest}" "${url}")"; then
        return 1
    fi
    if [[ "${http_code}" == "200" ]]; then
        return 0
    elif [[ "${http_code}" == "404" ]]; then
        return 2
    else
        warn "Download ${url} returned HTTP ${http_code}"
        return 1
    fi
}

# Downloads and verifies the prebuilt binary into TEMP_DIR/<asset>.
# Returns 0 if verified, 2 if the release exists but has no asset for this platform.
# Exits 1 immediately if the release itself is missing (404), on HTTP errors,
# or on checksum mismatch / missing checksum entry.
download_verified_release() {
    local asset="$1"
    local base_url="$2"
    local sums_file="${TEMP_DIR}/SHA256SUMS.txt"
    local bin_file="${TEMP_DIR}/${asset}"
    local sums_url="${base_url}/SHA256SUMS.txt"
    local rc=0

    fetch_url "${sums_url}" "${sums_file}" || rc=$?
    if [[ "${rc}" -eq 2 ]]; then
        error "Release ${RESOLVED_TAG:-${VERSION}} not found (HTTP 404 for ${sums_url})"
    elif [[ "${rc}" -ne 0 ]]; then
        error "Failed to download ${sums_url}"
    fi

    local asset_url="${base_url}/${asset}"
    rc=0
    fetch_url "${asset_url}" "${bin_file}" || rc=$?
    if [[ "${rc}" -eq 2 ]]; then
        return 2
    elif [[ "${rc}" -ne 0 ]]; then
        error "Failed to download ${asset_url}"
    fi

    local expected actual
    expected="$(lookup_expected_sha256 "${sums_file}" "${asset}")"
    if [[ -z "${expected}" ]]; then
        error "Checksum for ${asset} not found in SHA256SUMS.txt; refusing to install"
    fi

    actual="$(compute_sha256 "${bin_file}")"
    if [[ "${actual}" != "${expected}" ]]; then
        error "Checksum mismatch for ${asset}: expected ${expected}, got ${actual}; refusing to install"
    fi

    info "Verified SHA-256 for ${asset}: ${actual}"
    verify_attestation "${bin_file}"
    return 0
}

verify_attestation() {
    local bin_file="$1"
    if ! command_exists gh; then
        info "gh not installed; verified SHA-256 checksum only (install gh to verify GitHub attestations)"
        return 0
    fi
    if ! gh attestation --help >/dev/null 2>&1; then
        info "gh does not support 'attestation'; verified SHA-256 checksum only (upgrade gh to verify GitHub attestations)"
        return 0
    fi
    if ! gh auth status >/dev/null 2>&1; then
        info "gh is not authenticated; verified SHA-256 checksum only (run 'gh auth login' to verify GitHub attestations)"
        return 0
    fi
    if ! gh attestation verify "${bin_file}" --repo "${REPO_SLUG}" >/dev/null 2>&1; then
        error "GitHub attestation verification failed for $(basename "${bin_file}"); refusing to install"
    fi
    info "Verified GitHub build provenance attestation for $(basename "${bin_file}")"
}

install_binary_file() {
    local src="$1"
    local name dest staged
    name="$(bin_name)"
    dest="${INSTALL_DIR}/${name}"

    mkdir -p "${INSTALL_DIR}"
    staged="$(mktemp "${INSTALL_DIR}/.${name}.XXXXXX")"
    STAGED_FILES+=("${staged}")
    cp "${src}" "${staged}"
    chmod 0755 "${staged}"
    mv -f "${staged}" "${dest}"

    if [[ "$(uname -s)" == "Darwin" ]]; then
        xattr -d com.apple.quarantine "${dest}" 2>/dev/null || true
        if command_exists codesign; then
            codesign --force -s - "${dest}" 2>/dev/null || warn "Ad-hoc codesign failed for ${dest}"
        fi
    fi
}

fallback_cargo_install() {
    if ! command_exists cargo; then
        error "No prebuilt binary is available for this platform and cargo is not installed"
    fi
    local -a cargo_args=(install --git "${REPO_URL}" --locked)
    if [[ -n "${RESOLVED_TAG}" ]]; then
        cargo_args+=(--tag "${RESOLVED_TAG}")
        warn "No prebuilt binary for this platform in ${RESOLVED_TAG}; falling back to cargo install --git ${REPO_URL} --tag ${RESOLVED_TAG}"
    else
        warn "No prebuilt binary for this platform; falling back to cargo install --git ${REPO_URL}"
    fi
    local cargo_root="${TEMP_DIR}/cargo-root"
    local name
    name="$(bin_name)"
    cargo_args+=(--root "${cargo_root}" rust-docs-mcp)
    cargo "${cargo_args[@]}"
    install_binary_file "${cargo_root}/bin/${name}"
    info "Changed: installed ${name} to ${INSTALL_DIR}/${name} (via cargo install --git fallback)"
}

resolve_path() {
    local target="$1"
    if command_exists realpath; then
        realpath "${target}"
    elif command_exists readlink && readlink -f "${target}" >/dev/null 2>&1; then
        readlink -f "${target}"
    else
        local dir base link
        while [[ -L "${target}" ]]; do
            dir="$(cd -P "$(dirname "${target}")" && pwd)"
            link="$(readlink "${target}")"
            if [[ "${link}" == /* ]]; then
                target="${link}"
            else
                target="${dir}/${link}"
            fi
        done
        dir="$(cd -P "$(dirname "${target}")" && pwd)"
        base="$(basename "${target}")"
        printf '%s/%s' "${dir}" "${base}"
    fi
}

file_mode() {
    local target="$1"
    if stat -f '%Lp' "${target}" >/dev/null 2>&1; then
        stat -f '%Lp' "${target}"
    else
        stat -c '%a' "${target}"
    fi
}

print_suggested_allow_list() {
    cat <<'EOF'
[INFO] Suggested Claude Code permissions.allow entries (add manually if desired):
  "mcp__rust-docs__search_items",
  "mcp__rust-docs__get_item",
  "mcp__rust-docs__crate_overview",
  "mcp__rust-docs__cache_status",
  "mcp__rust-docs__cache_crate"
  (optional, destructive: "mcp__rust-docs__remove_crate")
EOF
}

python3_json_available() {
    command_exists python3 && python3 -c 'import json' >/dev/null 2>&1
}

rewrite_claude_allow_list() {
    local settings_path="$1"

    if [[ ! -f "${settings_path}" ]]; then
        info "Claude Code settings not found at ${settings_path}; skipping allow-list migration"
        print_suggested_allow_list
        return 0
    fi

    if python3_json_available; then
        local rc=0
        python3 - "${settings_path}" "${DRY_RUN}" <<'PY' || rc=$?
import json
import os
import stat
import sys
import tempfile

settings_path = sys.argv[1]
dry_run = sys.argv[2] == "1"

TOOL_MAP = {
    "mcp__rust-docs__cache_crate": "mcp__rust-docs__cache_crate",
    "mcp__rust-docs__remove_crate": "mcp__rust-docs__remove_crate",
    "mcp__rust-docs__list_cached_crates": "mcp__rust-docs__cache_status",
    "mcp__rust-docs__list_crate_versions": "mcp__rust-docs__cache_status",
    "mcp__rust-docs__get_crates_metadata": "mcp__rust-docs__cache_status",
    "mcp__rust-docs__cache_operations": "mcp__rust-docs__cache_status",
    "mcp__rust-docs__list_crate_items": "mcp__rust-docs__crate_overview",
    "mcp__rust-docs__search_items": "mcp__rust-docs__search_items",
    "mcp__rust-docs__search_items_preview": "mcp__rust-docs__search_items",
    "mcp__rust-docs__search_items_fuzzy": "mcp__rust-docs__search_items",
    "mcp__rust-docs__get_item_details": "mcp__rust-docs__get_item",
    "mcp__rust-docs__get_item_docs": "mcp__rust-docs__get_item",
    "mcp__rust-docs__get_item_source": "mcp__rust-docs__get_item",
    "mcp__rust-docs__get_dependencies": "mcp__rust-docs__crate_overview",
    "mcp__rust-docs__structure": "mcp__rust-docs__crate_overview",
}

real_target = os.path.realpath(settings_path)
real_parent = os.path.dirname(real_target)

with open(real_target, "rb") as fh:
    orig_bytes = fh.read()
try:
    data = json.loads(orig_bytes.decode("utf-8"))
except (UnicodeDecodeError, json.JSONDecodeError) as exc:
    sys.stderr.write(
        f"[WARN] Could not parse {settings_path} as JSON ({exc}); leaving file unchanged\n"
    )
    sys.exit(0)

if not isinstance(data, dict):
    sys.stderr.write(f"[WARN] {settings_path} does not contain a JSON object; leaving file unchanged\n")
    sys.exit(0)

permissions = data.get("permissions")
if permissions is None:
    permissions = {}
elif not isinstance(permissions, dict):
    sys.stderr.write(f"[WARN] permissions in {settings_path} is not a JSON object; leaving file unchanged\n")
    sys.exit(0)

before = permissions.get("allow")
if before is None:
    before = []
elif not isinstance(before, list):
    sys.stderr.write(f"[WARN] permissions.allow in {settings_path} is not a JSON array; leaving file unchanged\n")
    sys.exit(0)

has_rdm = any(isinstance(entry, str) and entry.startswith("mcp__rust-docs__") for entry in before)
if not has_rdm:
    print(f"[INFO] No existing mcp__rust-docs__* entries in {settings_path}; leaving allow list unchanged")
    sys.exit(20)

updated = []
seen = set()
for entry in before:
    mapped = TOOL_MAP.get(entry, entry) if isinstance(entry, str) else entry
    key = mapped if isinstance(mapped, str) else None
    if key is not None:
        if key in seen:
            continue
        seen.add(key)
    updated.append(mapped)

before_set = {e for e in before if isinstance(e, str)}
updated_set = {e for e in updated if isinstance(e, str)}
removed = [e for e in before if isinstance(e, str) and e not in updated_set]
added = [e for e in updated if isinstance(e, str) and e not in before_set]
kept_other = [e for e in before if not (isinstance(e, str) and e.startswith("mcp__rust-docs__"))]

if before == updated:
    print(f"[INFO] Claude Code allow list ({settings_path}): already up to date (no changes)")
    sys.exit(0)

if not dry_run and not (os.access(real_target, os.W_OK) and os.access(real_parent, os.W_OK)):
    sys.stderr.write(
        f"[WARN] {real_target} is not writable; skipping allow-list update. Update permissions.allow manually:\n"
    )
    for entry in updated:
        if isinstance(entry, str) and entry.startswith("mcp__rust-docs__"):
            print(f'  "{entry}"')
    sys.exit(0)

prefix = "[DRY-RUN] Would update" if dry_run else "[INFO] Changed:"
print(
    f"{prefix} Claude Code allow list in {settings_path} "
    f"(removed {len(removed)}, added {len(added)}, kept {len(kept_other)} other)"
)
for entry in removed:
    print(f"  - {entry}")
for entry in added:
    print(f"  + {entry}")

if dry_run:
    sys.exit(0)

permissions["allow"] = updated
data["permissions"] = permissions

orig_mode = stat.S_IMODE(os.stat(real_target).st_mode)
backup_path = f"{real_target}.bak"
bak_fd, bak_tmp = tempfile.mkstemp(prefix=".settings.bak.", dir=real_parent)
try:
    with os.fdopen(bak_fd, "wb") as fh:
        fh.write(orig_bytes)
        fh.flush()
        os.fsync(fh.fileno())
    os.chmod(bak_tmp, orig_mode)
    os.replace(bak_tmp, backup_path)
except Exception:
    if os.path.exists(bak_tmp):
        os.unlink(bak_tmp)
    raise

fd, tmp_path = tempfile.mkstemp(prefix=".settings.", dir=real_parent)
try:
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump(data, fh, indent=2, ensure_ascii=False)
        fh.write("\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.chmod(tmp_path, orig_mode)
    os.replace(tmp_path, real_target)
except Exception:
    if os.path.exists(tmp_path):
        os.unlink(tmp_path)
    raise
PY
        if [[ "${rc}" -eq 20 ]]; then
            print_suggested_allow_list
            return 0
        elif [[ "${rc}" -ne 0 ]]; then
            return "${rc}"
        fi
    elif command_exists jq; then
        local real_target real_dir current
        real_target="$(resolve_path "${settings_path}")"
        real_dir="$(dirname "${real_target}")"
        if [[ ! -s "${real_target}" ]]; then
            warn "${settings_path} is empty; leaving file unchanged"
            return 0
        fi
        current="$(cat "${real_target}")"
        if [[ -z "${current//[[:space:]]/}" ]]; then
            warn "${settings_path} is empty; leaving file unchanged"
            return 0
        fi
        if ! printf '%s' "${current}" | jq -e '
            type == "object"
            and (.permissions == null or (.permissions | type) == "object")
            and ((.permissions.allow // null) == null or ((.permissions.allow) | type) == "array")
        ' >/dev/null 2>&1; then
            warn "Could not parse ${settings_path} as valid settings JSON; leaving file unchanged"
            return 0
        fi
        local has_rdm
        has_rdm="$(printf '%s' "${current}" | jq -r '
            ((.permissions.allow // []) | any(type == "string" and startswith("mcp__rust-docs__")))
        ')"
        if [[ "${has_rdm}" != "true" ]]; then
            info "No existing mcp__rust-docs__* entries in ${settings_path}; leaving allow list unchanged"
            print_suggested_allow_list
            return 0
        fi
        local updated_json
        updated_json="$(printf '%s' "${current}" | jq '
            def tool_map: {
                "mcp__rust-docs__cache_crate": "mcp__rust-docs__cache_crate",
                "mcp__rust-docs__remove_crate": "mcp__rust-docs__remove_crate",
                "mcp__rust-docs__list_cached_crates": "mcp__rust-docs__cache_status",
                "mcp__rust-docs__list_crate_versions": "mcp__rust-docs__cache_status",
                "mcp__rust-docs__get_crates_metadata": "mcp__rust-docs__cache_status",
                "mcp__rust-docs__cache_operations": "mcp__rust-docs__cache_status",
                "mcp__rust-docs__list_crate_items": "mcp__rust-docs__crate_overview",
                "mcp__rust-docs__search_items": "mcp__rust-docs__search_items",
                "mcp__rust-docs__search_items_preview": "mcp__rust-docs__search_items",
                "mcp__rust-docs__search_items_fuzzy": "mcp__rust-docs__search_items",
                "mcp__rust-docs__get_item_details": "mcp__rust-docs__get_item",
                "mcp__rust-docs__get_item_docs": "mcp__rust-docs__get_item",
                "mcp__rust-docs__get_item_source": "mcp__rust-docs__get_item",
                "mcp__rust-docs__get_dependencies": "mcp__rust-docs__crate_overview",
                "mcp__rust-docs__structure": "mcp__rust-docs__crate_overview"
            };
            def dedup_preserve:
                reduce .[] as $item ([]; if ($item | type) == "string" and (index($item) != null) then . else . + [$item] end);
            .permissions = (.permissions // {}) |
            .permissions.allow = (
                (.permissions.allow // [])
                | map(if type == "string" and (tool_map[.] != null) then tool_map[.] else . end)
                | dedup_preserve
            )
        ')"
        if [[ -z "${updated_json}" ]]; then
            warn "jq produced empty output for ${settings_path}; leaving file unchanged"
            return 0
        fi
        local unchanged
        unchanged="$(printf '%s' "${current}" | jq --argjson updated "${updated_json}" '(.permissions.allow // []) == ($updated.permissions.allow // [])')"
        if [[ "${unchanged}" == "true" ]]; then
            info "Claude Code allow list (${settings_path}): already up to date (no changes)"
            return 0
        fi
        if [[ "${DRY_RUN}" -eq 1 ]]; then
            printf '%s' "${current}" | jq -r --arg path "${settings_path}" --argjson updated "${updated_json}" '
                (.permissions.allow // []) as $before |
                ($updated.permissions.allow // []) as $after |
                ($before | map(select(type == "string" and (. as $x | ($after | index($x)) == null)))) as $removed |
                ($after | map(select(type == "string" and (. as $x | ($before | index($x)) == null)))) as $added |
                ($before | map(select((type == "string" and startswith("mcp__rust-docs__")) | not))) as $kept |
                "[DRY-RUN] Would update Claude Code allow list in \($path) (removed \($removed | length), added \($added | length), kept \($kept | length) other)",
                ($removed[] | "  - \(.)"),
                ($added[] | "  + \(.)")
            '
        else
            if [[ ! -w "${real_target}" || ! -w "${real_dir}" ]]; then
                warn "${real_target} is not writable; skipping allow-list update. Update permissions.allow manually:"
                printf '%s' "${updated_json}" | jq -r '.permissions.allow[] | select(type == "string" and startswith("mcp__rust-docs__")) | "  \"" + . + "\""'
                return 0
            fi
            local orig_mode bak_tmp tmp_settings
            orig_mode="$(file_mode "${real_target}")"
            bak_tmp="$(mktemp "${real_dir}/.settings.bak.XXXXXX")"
            STAGED_FILES+=("${bak_tmp}")
            cp "${real_target}" "${bak_tmp}"
            chmod "${orig_mode}" "${bak_tmp}"
            mv -f "${bak_tmp}" "${real_target}.bak"
            tmp_settings="$(mktemp "${real_dir}/.settings.XXXXXX")"
            STAGED_FILES+=("${tmp_settings}")
            printf '%s\n' "${updated_json}" | tee "${tmp_settings}" >/dev/null
            chmod "${orig_mode}" "${tmp_settings}"
            mv -f "${tmp_settings}" "${real_target}"
            info "Changed: updated Claude Code allow list in ${settings_path}"
        fi
    else
        warn "Neither python3 nor jq is available; skipping Claude Code allow-list rewrite in ${settings_path}"
    fi
}

make_abs_path() {
    local p="$1"
    case "${p}" in
        /*) ;;
        *) p="$(pwd -P)/${p}" ;;
    esac
    local IFS='/' part
    local -a raw parts=()
    read -r -a raw <<< "${p}"
    for part in "${raw[@]}"; do
        case "${part}" in
            ""|".") ;;
            "..")
                if [[ "${#parts[@]}" -gt 0 ]]; then
                    unset "parts[$((${#parts[@]} - 1))]"
                    parts=("${parts[@]+"${parts[@]}"}")
                fi
                ;;
            *) parts+=("${part}") ;;
        esac
    done
    local out=""
    for part in "${parts[@]+"${parts[@]}"}"; do
        out="${out}/${part}"
    done
    printf '%s' "${out:-/}"
}

main() {
    INSTALL_DIR="$(make_abs_path "${INSTALL_DIR}")"
    if [[ "${VERSION}" != "latest" ]]; then
        validate_version_tag "${VERSION}"
    fi
    if [[ -n "${RELEASE_URL}" ]]; then
        validate_release_url "${RELEASE_URL}"
    fi
    local base_url asset="" name
    base_url="$(release_base_url)"
    name="$(bin_name)"

    if asset="$(detect_asset)"; then
        if [[ "${DRY_RUN}" -eq 1 ]]; then
            printf '[DRY-RUN] Would download %s/%s and verify SHA-256 against %s/SHA256SUMS.txt\n' \
                "${base_url}" "${asset}" "${base_url}"
            printf '[DRY-RUN] Would install %s to %s/%s\n' "${name}" "${INSTALL_DIR}" "${name}"
        else
            if ! command_exists curl; then
                error "curl is required to download release binaries"
            fi
            TEMP_DIR="$(mktemp -d)"
            local rc=0
            resolve_download_base || rc=$?
            if [[ "${rc}" -eq 2 ]]; then
                error "No published release found for ${VERSION}"
            elif [[ "${rc}" -ne 0 ]]; then
                error "Failed to resolve release ${VERSION}"
            fi
            rc=0
            download_verified_release "${asset}" "${DOWNLOAD_BASE}" || rc=$?
            if [[ "${rc}" -eq 0 ]]; then
                local dest="${INSTALL_DIR}/${name}"
                if [[ -f "${dest}" ]]; then
                    cp -p "${dest}" "${TEMP_DIR}/prev-binary"
                    PREV_BINARY_BACKUP="${TEMP_DIR}/prev-binary"
                    PREV_BINARY_DEST="${dest}"
                fi
                install_binary_file "${TEMP_DIR}/${asset}"
                if "${dest}" --version >/dev/null 2>&1; then
                    PREV_BINARY_BACKUP=""
                    PREV_BINARY_DEST=""
                    info "Changed: installed ${name} to ${dest} (prebuilt ${asset})"
                else
                    warn "Prebuilt binary ${dest} failed '--version' check; falling back to cargo"
                    rm -f "${dest}"
                    if command_exists cargo; then
                        fallback_cargo_install
                        PREV_BINARY_BACKUP=""
                        PREV_BINARY_DEST=""
                    else
                        error "Prebuilt binary failed '--version' check and cargo is not installed"
                    fi
                fi
            elif [[ "${rc}" -eq 2 ]]; then
                fallback_cargo_install
            else
                exit 1
            fi
        fi
    else
        if [[ "${DRY_RUN}" -eq 1 ]]; then
            printf '[DRY-RUN] No prebuilt binary for %s/%s; would fall back to cargo install --git %s\n' \
                "$(uname -s)" "$(uname -m)" "${REPO_URL}"
            printf '[DRY-RUN] Would install %s to %s/%s\n' "${name}" "${INSTALL_DIR}" "${name}"
        else
            if ! command_exists curl; then
                error "curl is required to verify release metadata"
            fi
            TEMP_DIR="$(mktemp -d)"
            local rc=0
            resolve_download_base || rc=$?
            if [[ "${rc}" -eq 2 ]]; then
                error "No published release found for ${VERSION}"
            elif [[ "${rc}" -ne 0 ]]; then
                error "Failed to resolve release ${VERSION}"
            fi
            rc=0
            fetch_url "${DOWNLOAD_BASE}/SHA256SUMS.txt" "${TEMP_DIR}/SHA256SUMS.txt" || rc=$?
            if [[ "${rc}" -eq 2 ]]; then
                error "Release ${RESOLVED_TAG:-${VERSION}} not found (HTTP 404 for ${DOWNLOAD_BASE}/SHA256SUMS.txt)"
            elif [[ "${rc}" -ne 0 ]]; then
                error "Failed to verify release ${RESOLVED_TAG:-${VERSION}}"
            fi
            fallback_cargo_install
        fi
    fi

    rewrite_claude_allow_list "${CLAUDE_SETTINGS}"

    if [[ "${DRY_RUN}" -eq 0 && ":${PATH}:" != *":${INSTALL_DIR}:"* ]]; then
        warn "${INSTALL_DIR} is not in your PATH; add: export PATH=\"${INSTALL_DIR}:\$PATH\""
    fi

    if [[ "${DRY_RUN}" -eq 0 ]] && command_exists claude && claude --version >/dev/null 2>&1; then
        local reply="n"
        if [[ -t 0 ]]; then
            read -r -p "Register rust-docs-mcp with Claude Code (claude mcp add)? [y/N] " -n 1 reply || reply="n"
            printf '\n'
        elif [[ -r /dev/tty && -w /dev/tty ]] && (exec </dev/tty >/dev/tty) 2>/dev/null; then
            printf 'Register rust-docs-mcp with Claude Code (claude mcp add)? [y/N] ' >/dev/tty
            read -r -n 1 reply </dev/tty || reply="n"
            printf '\n' >/dev/tty
        fi
        if [[ "${reply}" =~ ^[Yy]$ ]]; then
            if claude mcp add rust-docs -s user "${INSTALL_DIR}/${name}" -t stdio; then
                info "Changed: registered rust-docs MCP server in Claude Code"
            else
                warn "Failed to register rust-docs in Claude Code; run manually: claude mcp add rust-docs -s user ${INSTALL_DIR}/${name} -t stdio"
            fi
        fi
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --install-dir)
            [[ $# -ge 2 ]] || error "--install-dir requires a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --version)
            [[ $# -ge 2 ]] || error "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --claude-settings)
            [[ $# -ge 2 ]] || error "--claude-settings requires a value"
            CLAUDE_SETTINGS="$2"
            shift 2
            ;;
        --release-url)
            [[ $# -ge 2 ]] || error "--release-url requires a value"
            RELEASE_URL="$2"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            error "Unknown option: $1"
            ;;
    esac
done

main
