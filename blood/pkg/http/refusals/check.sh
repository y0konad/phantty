#!/bin/sh
# Checks each fixture here on its own against a staged http workspace: every one must be refused,
# with the kind its first line ends on. Stages a temporary workspace so the caller's checkout is
# never touched. Line 2/3 `/// expect: ...` overrides the expected reason; it is optional for
# fixtures listed in fixture_expect_reason and required for new fixtures absent from the table.
# Line 2/3 `/// anchor: ...` overrides the expected diagnostic anchor. Rejects all 21 BIR trap
# names from compiler/bir/types.blood, eval gaps, and workspaces whose TMPDIR has a .blood
# directory component.
#
# Usage: sh pkg/http/refusals/check.sh [--blood PATH] [--db DIR] [fixture ...]
set -u
unset CDPATH BLOOD_DB
BLOOD_DAEMON=0
BLOOD_STD_STORE=${BLOOD_STD_STORE:-0}
export BLOOD_DAEMON BLOOD_STD_STORE
blood=
db=
has_db=0
while [ $# -gt 0 ]; do
    case "$1" in
        --blood)
            [ $# -ge 2 ] || { echo "FAIL: --blood needs a path" >&2; exit 2; }
            blood=$2
            [ -n "$blood" ] || { echo "FAIL: --blood must not be empty" >&2; exit 2; }
            shift 2
            ;;
        --blood=*)
            blood=${1#--blood=}
            [ -n "$blood" ] || { echo "FAIL: --blood must not be empty" >&2; exit 2; }
            shift
            ;;
        --db)
            [ $# -ge 2 ] || { echo "FAIL: --db needs a directory" >&2; exit 2; }
            has_db=1
            db=$2
            [ -n "$db" ] || { echo "FAIL: --db must not be empty" >&2; exit 2; }
            shift 2
            ;;
        --db=*)
            has_db=1
            db=${1#--db=}
            [ -n "$db" ] || { echo "FAIL: --db must not be empty" >&2; exit 2; }
            shift
            ;;
        -h|--help)
            echo "Usage: sh pkg/http/refusals/check.sh [--blood PATH] [--db DIR] [fixture ...]"
            exit 0
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "FAIL: unknown option $1" >&2
            exit 2
            ;;
        *)
            break
            ;;
    esac
done
blood=${blood:-blood}
script_dir=$(dirname -- "$0") || exit 1
here=$(cd -- "$script_dir" && pwd -P) || exit 1
repo=$(cd -- "$here/../../.." && pwd -P) || exit 1
# shellcheck source-path=SCRIPTDIR
# shellcheck source=../../../tools/refusal-verdict.sh
. "$repo/tools/refusal-verdict.sh"
refusal_resolve_blood "$blood" || exit 1
blood=$rv_blood
check_not_in_dot_blood() {
    checked_path=$1
    case "/$checked_path" in
        */.blood|*/.blood/*)
            echo "FAIL: TMPDIR must not contain a .blood directory component ($checked_path)" >&2
            exit 2
            ;;
    esac
}
resolve_existing_ancestor() {
    cur=$1
    while [ ! -e "$cur" ] && [ "$cur" != "/" ] && [ "$cur" != "." ]; do
        next=$(dirname -- "$cur") || return 1
        [ "$next" != "$cur" ] || break
        cur=$next
    done
    if [ -d "$cur" ]; then
        (cd -- "$cur" && pwd -P) || return 1
    elif [ -e "$cur" ]; then
        printf '%s\n' "$cur"
    fi
}
if [ -n "${TMPDIR:-}" ]; then
    check_not_in_dot_blood "$TMPDIR"
    tmpdir_anc=$(resolve_existing_ancestor "$TMPDIR" || true)
    if [ -n "$tmpdir_anc" ]; then
        check_not_in_dot_blood "$tmpdir_anc"
    fi
fi
tmp_raw=$(mktemp -d) || exit 1
[ -n "$tmp_raw" ] || exit 1
tmp="$tmp_raw"
remove_tree() {
    target=$1
    [ -n "$target" ] || return 0
    if [ -L "$target" ]; then
        rm -f -- "$target"
        return $?
    fi
    if [ -d "$target" ]; then
        find "$target" -type d ! -perm -u+w -exec chmod -- u+w {} + 2>/dev/null || true
    fi
    rm -rf -- "$target"
}
cleanup() {
    [ -n "${tmp:-}" ] || return 0
    remove_tree "$tmp"
}
trap cleanup EXIT
trap 'cleanup; trap - EXIT; exit 130' INT
trap 'cleanup; trap - EXIT; exit 143' TERM
tmp_abs=$(cd -- "$tmp_raw" && pwd -P) || exit 1
tmp="$tmp_abs"
check_not_in_dot_blood "$tmp_abs"

if [ "$has_db" -eq 1 ]; then
    [ -n "$db" ] && [ -d "$db" ] || { echo "FAIL: --db $db is not a directory" >&2; exit 2; }
    db_real=$(cd -- "$db" && pwd -P) || exit 2
    [ ! -L "$db_real/k2" ] || { echo "FAIL: --db must not contain symlinks (found $db_real/k2)" >&2; exit 2; }
    [ -d "$db_real/k2" ] || { echo "FAIL: --db must point to a Blood store directory containing k2/ (e.g. .blood/store-main)" >&2; exit 2; }
    links=$(find "$db_real" -type l -print) || { echo "FAIL: could not scan --db $db" >&2; exit 2; }
    if [ -n "$links" ]; then
        first_link=$(printf '%s\n' "$links" | head -n 1)
        echo "FAIL: --db must not contain symlinks (found $first_link)" >&2
        exit 2
    fi
fi

if [ $# -gt 0 ]; then
    for arg in "$@"; do
        case "$arg" in
            */*)
                [ ! -L "$arg" ] && [ -f "$arg" ] || { echo "FAIL: unknown fixture $arg" >&2; exit 2; }
                arg_parent=$(dirname -- "$arg") || { echo "FAIL: unknown fixture $arg" >&2; exit 2; }
                arg_base=$(basename -- "$arg") || { echo "FAIL: unknown fixture $arg" >&2; exit 2; }
                arg_dir=$(cd -- "$arg_parent" 2>/dev/null && pwd -P) || { echo "FAIL: unknown fixture $arg" >&2; exit 2; }
                if [ "$arg_dir" != "$here" ]; then
                    echo "FAIL: fixture must live in $here: $arg" >&2
                    exit 2
                fi
                [ ! -L "$here/$arg_base" ] || { echo "FAIL: unknown fixture $arg" >&2; exit 2; }
                case "$arg_base" in
                    *.blood) [ -n "${arg_base%.blood}" ] || { echo "FAIL: unknown fixture $arg" >&2; exit 2; } ;;
                    *)
                        echo "FAIL: fixture must live in $here: $arg" >&2
                        exit 2
                        ;;
                esac
                target="$here/$arg_base"
                ;;
            *)
                name=${arg%.blood}
                if [ -z "$name" ] || [ -L "$here/$name.blood" ] || [ ! -f "$here/$name.blood" ]; then
                    echo "FAIL: unknown fixture $arg" >&2
                    exit 2
                fi
                target="$here/$name.blood"
                ;;
        esac
        printf '%s\n' "$target" >> "$tmp/fixtures.list" || exit 1
    done
else
    for f in "$here"/*.blood; do
        if [ -L "$f" ]; then
            echo "FAIL: fixture must not be a symlink: $f" >&2
            exit 2
        fi
        [ -f "$f" ] || continue
        printf '%s\n' "$f" >> "$tmp/fixtures.list" || exit 1
    done
fi
[ -s "$tmp/fixtures.list" ] || { echo "FAIL: no refusal fixtures found" >&2; exit 1; }

use_reflink=0
: > "$tmp/.probe-src" || exit 1
if cp -R -P -p --reflink=auto -- "$tmp/.probe-src" "$tmp/.probe-dst" 2>/dev/null; then
    use_reflink=1
fi
rm -f -- "$tmp/.probe-src" "$tmp/.probe-dst"

copy_tree() {
    src=$1
    dst=$2
    if [ -e "$dst" ] || [ -L "$dst" ]; then
        remove_tree "$dst" || return 1
    fi
    if [ "$use_reflink" -eq 1 ]; then
        cp -R -P -p --reflink=auto -- "$src" "$dst"
    else
        cp -R -P -p -- "$src" "$dst"
    fi
}

fixture_expect_reason() {
    case "$1" in
        api_ambiguous_body) printf '%s\n' 'ambiguous second unannotated body parameter' ;;
        api_body_plan_lowercase) printf '%s\n' 'unknown `body_plan` `.buffer`' ;;
        api_body_plan_str) printf '%s\n' '`body_plan` must be `.Discard`' ;;
        api_conflicting_bind) printf '%s\n' 'may specify at most one binding attribute' ;;
        api_dup_cookie) printf '%s\n' 'duplicate cookie parameter `sid`' ;;
        api_dup_header) printf '%s\n' 'duplicate header parameter `x-tok`' ;;
        api_duplicate_route) printf '%s\n' 'duplicate route `Get /items/{b}`' ;;
        api_encoding_str) printf '%s\n' '`encoding` must be `.Strict` or `.Encoded`' ;;
        api_head_body) printf '%s\n' 'cannot return a response body' ;;
        api_kind_lowercase) printf '%s\n' 'unknown route `kind` `.reply`' ;;
        api_kind_str) printf '%s\n' '`kind` must be `.Reply`' ;;
        api_kind_stream) printf '%s\n' 'unknown route `kind` `.stream`' ;;
        api_last_wins_vec) printf '%s\n' 'is not valid on a repeated' ;;
        api_lowercase_variant) printf '%s\n' 'unknown `encoding` `.strict`' ;;
        api_missing_route) printf '%s\n' 'requires a route attribute' ;;
        api_mount_with_bind) printf '%s\n' 'do not accept parameter binding attributes' ;;
        api_non_service) printf '%s\n' 'requires a `service` target' ;;
        api_raw_and_mut_req) printf '%s\n' 'cannot combine `@http.raw_body` `[u8]` with `@http.request`' ;;
        api_reserved_clone) printf '%s\n' 'operation name `clone` collides with built-in' ;;
        api_reserved_copy) printf '%s\n' 'operation name `copy` collides with built-in' ;;
        api_reserved_of) printf '%s\n' 'expands duplicate output `fn ReservedOfApi.Url.of`' ;;
        api_reserved_to_owned) printf '%s\n' 'operation name `to_owned` collides with built-in' ;;
        api_spool_no_max) printf '%s\n' '`body_plan: .Spool` requires an explicit `max_body: <bytes>`' ;;
        api_static_prefix_param) printf '%s\n' 'must be a static prefix without' ;;
        api_unbound_path) printf '%s\n' 'is not bound by any parameter' ;;
        api_unknown_bind_param) printf '%s\n' 'names unknown parameter `typo`' ;;
        api_view_param) printf '%s\n' 'omit `view` on parameter `id`' ;;
        flight_id_empty|flight_id_literal) printf '%s\n' 'priv struct literal' ;;
        flight_id_read) printf '%s\n' 'priv struct pattern' ;;
        flight_id_write) printf '%s\n' 'sealed_field_write: raw' ;;
        read_reply_body) printf '%s\n' 'use of moved value `text`' ;;
        *) return 0 ;;
    esac
}

fixture_expect_anchor() {
    case "$1" in
        api_ambiguous_body) printf '%s\n' '(Api_for_AmbiguousBody)' ;;
        api_body_plan_lowercase) printf '%s\n' '(Api_for_BodyPlanLowercaseApi)' ;;
        api_body_plan_str) printf '%s\n' '(Api_for_BodyPlanStrApi)' ;;
        api_conflicting_bind) printf '%s\n' '(Api_for_ConflictingBind)' ;;
        api_dup_cookie) printf '%s\n' '(Api_for_DupCookieApi)' ;;
        api_dup_header) printf '%s\n' '(Api_for_DupHeaderApi)' ;;
        api_duplicate_route) printf '%s\n' '(Api_for_DuplicateRoute)' ;;
        api_encoding_str) printf '%s\n' '(Api_for_EncodingStrApi)' ;;
        api_head_body) printf '%s\n' '(Api_for_HeadBodyApi)' ;;
        api_kind_lowercase) printf '%s\n' '(Api_for_KindLowercaseApi)' ;;
        api_kind_str) printf '%s\n' '(Api_for_KindStrApi)' ;;
        api_kind_stream) printf '%s\n' '(Api_for_KindStreamApi)' ;;
        api_last_wins_vec) printf '%s\n' '(Api_for_LastWinsVec)' ;;
        api_lowercase_variant) printf '%s\n' '(Api_for_LowercaseVariantApi)' ;;
        api_missing_route) printf '%s\n' '(Api_for_MissingRoute)' ;;
        api_mount_with_bind) printf '%s\n' '(Api_for_MountWithBind)' ;;
        api_non_service) printf '%s\n' 'at pkg/http/zz_refusal_probe.blood:' ;;
        api_raw_and_mut_req) printf '%s\n' '(Api_for_RawAndMutReq)' ;;
        api_reserved_clone) printf '%s\n' '(Api_for_ReservedCloneApi)' ;;
        api_reserved_copy) printf '%s\n' '(Api_for_ReservedCopyApi)' ;;
        api_reserved_of) printf '%s\n' 'at pkg/http/zz_refusal_probe.blood:' ;;
        api_reserved_to_owned) printf '%s\n' '(Api_for_ReservedToOwnedApi)' ;;
        api_spool_no_max) printf '%s\n' '(Api_for_SpoolNoMax)' ;;
        api_static_prefix_param) printf '%s\n' '(Api_for_DynamicPrefix)' ;;
        api_unbound_path) printf '%s\n' '(Api_for_UnboundPath)' ;;
        api_unknown_bind_param) printf '%s\n' '(Api_for_UnknownBindParam)' ;;
        api_view_param) printf '%s\n' '(Api_for_ViewParam)' ;;
        flight_id_read) printf '%s\n' '(http.refusals.read_flight_id)' ;;
        *) printf '%s\n' 'at pkg/http/zz_refusal_probe.blood:' ;;
    esac
}

ws="$tmp/ws"
mkdir -p -- "$ws/pkg/http" || exit 1
copy_tree "$repo/std" "$ws/std" || exit 1
copy_tree "$repo/pkg/schedule" "$ws/pkg/schedule" || exit 1
copy_tree "$repo/pkg/tls" "$ws/pkg/tls" || exit 1
copy_tree "$repo/pkg/verify" "$ws/pkg/verify" || exit 1
for entry in "$repo"/pkg/http/*; do
    [ -e "$entry" ] || continue
    base=$(basename -- "$entry") || exit 1
    case "$base" in
        zz_refusal_probe.blood|*_tests.blood) continue ;;
        tls)
            mkdir -p -- "$ws/pkg/http/tls" || exit 1
            for sub in "$entry"/*; do
                [ -e "$sub" ] || continue
                sbase=$(basename -- "$sub") || exit 1
                case "$sbase" in
                    zz_refusal_probe.blood|*_tests.blood) continue ;;
                esac
                copy_tree "$sub" "$ws/pkg/http/tls/$sbase" || exit 1
            done
            ;;
        *) copy_tree "$entry" "$ws/pkg/http/$base" || exit 1 ;;
    esac
done
chmod -- u+w "$ws/pkg/http" 2>/dev/null || true

members='"std", "pkg/schedule", "pkg/tls"'
if [ -f "$repo/pkg/tls/io/package.blood" ]; then
    members="$members, \"pkg/tls/io\""
fi
members="$members, \"pkg/verify\", \"pkg/http\""
if [ -f "$repo/pkg/http/tls/package.blood" ]; then
    members="$members, \"pkg/http/tls\""
fi
printf 'Workspace {\n    members: [%s]\n}\n' "$members" > "$ws/workspace.blood" || exit 1

if [ "$has_db" -eq 1 ]; then
    copy_tree "$db_real" "$tmp/base.db" || exit 1
    links=$(find "$tmp/base.db" -type l -print) || { echo "FAIL: could not scan --db $db" >&2; exit 1; }
    if [ -n "$links" ]; then
        first_link=$(printf '%s\n' "$links" | head -n 1)
        echo "FAIL: --db must not contain symlinks (found $first_link)" >&2
        exit 2
    fi
    chmod -R -- u+w "$tmp/base.db" || exit 1
else
    (cd -- "$ws" && "$blood" --db "$tmp/base.db" load --stage-only . >/dev/null) || { echo "FAIL: load --stage-only failed" >&2; exit 1; }
fi

fail=0
checked=0
probe="$ws/pkg/http/zz_refusal_probe.blood"
while IFS= read -r f; do
    name=$(basename -- "$f" .blood) || exit 1
    checked=$((checked + 1))
    kind=$(sed -n '1s/.*: \([a-z0-9_][a-z0-9_]*\)\.$/\1/p' "$f")
    if [ -z "$kind" ]; then
        echo "FAIL $name: first line names no refusal kind"
        fail=1
        continue
    fi
    expect_line=$(sed -n '2,3{/^\/\/\/ expect:/{p;q;};}' "$f")
    if [ -n "$expect_line" ]; then
        expect_reason=${expect_line#'/// expect:'}
        expect_reason=${expect_reason# }
        case "$expect_reason" in
            *[![:space:]]*) ;;
            *)
                echo "FAIL $name: empty or whitespace-only /// expect: override"
                fail=1
                continue
                ;;
        esac
    else
        expect_reason=$(fixture_expect_reason "$name")
    fi
    if [ -z "$expect_reason" ]; then
        echo "FAIL $name: missing expected reason (add /// expect: or entry in fixture_expect_reason)"
        fail=1
        continue
    fi
    anchor_line=$(sed -n '2,3{/^\/\/\/ anchor:/{p;q;};}' "$f")
    if [ -n "$anchor_line" ]; then
        anchor=${anchor_line#'/// anchor:'}
        anchor=${anchor# }
        case "$anchor" in
            *[![:space:]]*) ;;
            *)
                echo "FAIL $name: empty or whitespace-only /// anchor: override"
                fail=1
                continue
                ;;
        esac
    else
        anchor=$(fixture_expect_anchor "$name")
    fi
    if [ -z "$anchor" ]; then
        echo "FAIL $name: missing expected anchor (add /// anchor: or entry in fixture_expect_anchor)"
        fail=1
        continue
    fi
    if ! copy_tree "$tmp/base.db" "$tmp/one.db"; then
        remove_tree "$tmp/one.db"
        echo "FAIL $name: could not copy store"
        fail=1
        continue
    fi
    rm -f -- "$probe"
    if ! cp -- "$f" "$probe"; then
        rm -f -- "$probe"
        remove_tree "$tmp/one.db"
        echo "FAIL $name: could not copy fixture"
        fail=1
        continue
    fi
    out=$(cd -- "$ws" && "$blood" --db "$tmp/one.db" --color never check pkg/http/zz_refusal_probe.blood 2>&1)
    rc=$?
    rm -f -- "$probe"
    remove_tree "$tmp/one.db"
    if ! refusal_check_verdict "$name" "$rc" "$out" "$kind" "$anchor" "$expect_reason"; then
        fail=1
    fi
done < "$tmp/fixtures.list"
if [ "$checked" -eq 0 ]; then
    echo "FAIL: no refusal fixtures found" >&2
    fail=1
fi
exit $fail
