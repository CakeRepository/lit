# lit's runner guard. Every lit action step sources this file before it runs lit.
#
# Why: a self-hosted runner deletes and re-downloads its _work/_actions folder before each job. In a container
# job lit runs as root, while that folder belongs to the runner's own user. Any file lit leaves there is
# root-owned, the runner can't delete it, and every later job on that runner fails at "Set up job" (Nov 25
# 2026: root-owned __pycache__ broke all three orchestrator runners of a repository using lit).
#
# What it does:
#   - tells Python to write no bytecode, in lit and in every Python process lit starts;
#   - lists lit's own code folders (concurrent_merge/ and actions/) before the step, and on exit removes
#     anything new in them, gives anything not owned by the runner's user back to that user, warns, and fails
#     the step if something still can't be removed, naming the command that fixes the runner;
#   - hands files the step created under the runner's workspace, temp and home folders, and the cache-dir lit
#     keeps between jobs, back to the folder's owner, so the runner can clean them too.
#   - cleans up with the PATH it was sourced with, so a step that changes PATH can't hide the tools the
#     cleanup needs, and if its own scratch folder still can't be removed, hands that back too and says so.
# A job that runs as the runner's own user (no container) has nothing to hand back and nothing changes.

export PYTHONDONTWRITEBYTECODE=1
export PYTHONPYCACHEPREFIX="${RUNNER_TEMP:-/tmp}/lit-pycache"

lit_guard_path="${PATH:-}"
lit_guard_root="$(cd "$GITHUB_ACTION_PATH/../.." && pwd -P)"
lit_guard_owner_of() { stat -c %u "$1" 2>/dev/null || stat -f %u "$1"; }
lit_guard_group_of() { stat -c %g "$1" 2>/dev/null || stat -f %g "$1"; }
lit_guard_owner="$(lit_guard_owner_of "$lit_guard_root")"
lit_guard_group="$(lit_guard_group_of "$lit_guard_root")"
lit_guard_dir="$(mktemp -d "${RUNNER_TEMP:-/tmp}/lit-guard.XXXXXX")"
lit_guard_list() { (cd "$lit_guard_root" && find concurrent_merge actions -print | LC_ALL=C sort); }
# The marker first: the hand-back below covers what is not older than it, and the listing is root's too.
touch "$lit_guard_dir/marker"
lit_guard_list > "$lit_guard_dir/before"

lit_guard_finish() {
  local status=$? new left d owner
  set +e +o pipefail
  export PATH="$lit_guard_path"
  lit_guard_list > "$lit_guard_dir/after"
  # Only the topmost new path of each new tree: removing it removes what is under it.
  new="$(LC_ALL=C comm -13 "$lit_guard_dir/before" "$lit_guard_dir/after" | awk 'p=="" || index($0, p "/") != 1 { print; p=$0 }')"
  if [ -n "$new" ]; then
    echo "::warning title=lit wrote into its action folder::lit removed what it left in $lit_guard_root, so the runner can still clean it: $(echo "$new" | head -5 | tr '\n' ' ')"
    (cd "$lit_guard_root" && echo "$new" | while IFS= read -r p; do rm -rf -- "$p"; done)
  fi
  if [ "$(id -u)" = "0" ]; then
    (cd "$lit_guard_root" && find concurrent_merge actions ! -uid "$lit_guard_owner" -exec chown -h "$lit_guard_owner:$lit_guard_group" {} +)
  fi
  left="$(cd "$lit_guard_root" && find concurrent_merge actions ! -uid "$lit_guard_owner" -print | head -5)"
  if [ -n "$left" ]; then
    echo "::error title=lit left files the runner can't remove::These are not owned by the runner's user, so this runner's next job will fail at Set up job: $(echo "$left" | tr '\n' ' '). As root on the runner, run: rm -rf $lit_guard_root"
    status=1
  fi
  # Hand back what this step created under the runner's workspace, temp and home folders.
  if [ "$(id -u)" = "0" ]; then
    for d in "${GITHUB_WORKSPACE:-}" "${RUNNER_TEMP:-}" "${HOME:-}"; do
      [ -n "$d" ] && [ -d "$d" ] || continue
      [ "$(lit_guard_owner_of "$d")" != "0" ] || continue
      # A new file can share the marker's timestamp on coarse filesystems.
      find "$d" -uid 0 -exec bash -c '
        marker=$1 owner=$2
        shift 2
        changed=()
        for path do
          [[ "$marker" -nt "$path" ]] || changed+=("$path")
        done
        if (( ${#changed[@]} )); then chown -h "$owner" "${changed[@]}"; fi
      ' bash "$lit_guard_dir/marker" "$(lit_guard_owner_of "$d"):$(lit_guard_group_of "$d")" {} + 2>/dev/null
    done
    # A cache-dir lit keeps between jobs may sit elsewhere in the runner's folders. lit made it as root, so
    # hand all of it to the owner of the folder that holds it.
    if [ -n "${LIT_CACHE:-}" ] && [ -d "$LIT_CACHE" ]; then
      d="$(dirname "$(cd "$LIT_CACHE" && pwd -P)")"
      if [ "$(lit_guard_owner_of "$d")" != "0" ]; then
        find "$LIT_CACHE" ! -uid "$(lit_guard_owner_of "$d")" -exec chown -h "$(lit_guard_owner_of "$d"):$(lit_guard_group_of "$d")" {} + 2>/dev/null
      fi
    fi
  fi
  rm -rf "$lit_guard_dir"
  # The scratch folder holds root's files in the runner's temp folder. If it is still there (no rm on PATH,
  # or rm failed), hand all of it back whatever its age, and check that rather than assume it.
  if [ -e "$lit_guard_dir" ]; then
    d="${lit_guard_dir%/*}"
    owner="$(lit_guard_owner_of "$d")"
    left=""
    if [ "$owner" != "0" ]; then
      if [ "$(id -u)" = "0" ]; then
        chown -R -h "$owner:$(lit_guard_group_of "$d")" "$lit_guard_dir"
      fi
      left="$(find "$lit_guard_dir" ! -uid "$owner" -print)" || left="$lit_guard_dir"
    fi
    if [ -z "$left" ]; then
      echo "::warning title=lit could not remove its scratch folder::$lit_guard_dir is left behind. Its owner can remove it."
    else
      echo "::error title=lit left files the runner can't remove::$lit_guard_dir could not be removed or handed back to the owner of $d. As root on the runner, run: rm -rf $lit_guard_dir"
      status=1
    fi
  fi
  exit "$status"
}
trap lit_guard_finish EXIT
