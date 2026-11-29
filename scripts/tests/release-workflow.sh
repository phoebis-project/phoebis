#!/usr/bin/env bash
# Takes the run block of one step out of .github/workflows/release.yml as the file holds it and runs it under bash -e
# against a throwaway tree, with the event's values in its environment and a GITHUB_OUTPUT file of its own. The cases
# pin the refusals of the release arm of the guard's step, which no run short of a release reaches, and the changelog
# section check of its other arm, which no run over the real tree can fail, since the real changelog holds the
# version's section. The cases of the job publish pin the checks ahead of its tags, which no run short of a release
# reaches either. A step is selected by its id or by a text of its block, so no step needs an id for a case. The yaml
# module of python3 reads the workflow where it loads, and yq otherwise, since a host or a runner image can hold one of
# the two alone.
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
workflow="$here/.github/workflows/release.yml"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL $1" >&2; exit 1; }

# Prints the run block of one step of a job. The selector is the step's id, or ~<text> for the one run block of the
# job that holds the text. Fails where the job holds no such block or more than one.
block() {
  local job=$1 step=$2
  if python3 -I -c 'import yaml' 2> /dev/null; then
    python3 -I - "$workflow" "$job" "$step" <<'PY'
import sys

import yaml

file, job, step = sys.argv[1:4]
with open(file, encoding="utf-8") as handle:
    steps = yaml.safe_load(handle)["jobs"][job]["steps"]
if step.startswith("~"):
    blocks = [entry["run"] for entry in steps if step[1:] in entry.get("run", "")]
else:
    blocks = [entry["run"] for entry in steps if entry.get("id") == step and "run" in entry]
if len(blocks) != 1:
    sys.exit(f"{file}: the job {job} holds {len(blocks)} run blocks for {step}")
sys.stdout.write(blocks[0])
PY
  elif command -v yq > /dev/null; then
    # The values reach yq through the environment, so no text of a selector is read as part of the expression. A step
    # with no run is left out ahead of contains, since the manual does not say what contains answers for a null.
    local filter count
    if [[ $step == "~"* ]]; then
      filter='select(has("run")) | select(.run | contains(strenv(text)))'
    else
      filter='select(has("run") and .id == strenv(step))'
    fi
    count=$(job=$job step=$step text=${step:1} yq "[.jobs[strenv(job)].steps[] | $filter] | length" "$workflow")
    [ "$count" = 1 ] || fail "$workflow: the job $job holds $count run blocks for $step"
    job=$job step=$step text=${step:1} yq ".jobs[strenv(job)].steps[] | $filter | .run" "$workflow"
  else
    fail "neither the yaml module of python3 nor yq reads the workflow"
  fi
}

# Makes a throwaway tree and prints its path: a Cargo.toml whose [workspace.package] states the version, and a
# docs/site/changelog.md with one line "## <heading>" per heading.
new_tree() {
  local tree heading
  tree=$(mktemp -d "$tmp/tree.XXXXXX")
  printf '[workspace.package]\nversion = "%s"\n' "$1" > "$tree/Cargo.toml"
  shift
  mkdir -p "$tree/docs/site"
  : > "$tree/docs/site/changelog.md"
  for heading in "$@"; do
    echo "## $heading" >> "$tree/docs/site/changelog.md"
  done
  echo "$tree"
}

# Runs a block file under bash -e inside a tree. GITHUB_OUTPUT is the emptied file $tmp/output, GITHUB_REPOSITORY an
# invented name, and each NAME=value joins the environment. Sets $status to the block's own status. The block's own
# lines go to $tmp/block.log, which expect_status prints where the status differs.
run_block() {
  local file=$1 tree=$2
  shift 2
  : > "$tmp/output"
  status=0
  env -C "$tree" GITHUB_OUTPUT="$tmp/output" GITHUB_REPOSITORY=Example-Owner/example "$@" bash -e "$file" \
    > "$tmp/block.log" 2>&1 || status=$?
}

# FAIL <case> where $status differs.
expect_status() {
  if [ "$status" != "$2" ]; then
    cat "$tmp/block.log" >&2
    fail "$1 ended with status $status"
  fi
}

# FAIL <case> where $tmp/output holds no line equal to <line>.
expect_output() {
  grep -Fqx -- "$2" "$tmp/output" || fail "$1 wrote no line $2"
}

block guard decide > "$tmp/decide.sh"

# The tree holds the tag's section, so the compare with the version alone refuses the tag.
tree=$(new_tree 0.1.0 0.1.0 0.2.0)
run_block "$tmp/decide.sh" "$tree" EVENT=release TAG=0.2.0 PRERELEASE=false
expect_status "a release whose tag differs from the workspace version" 1

tree=$(new_tree 0.1.0 0.0.9)
run_block "$tmp/decide.sh" "$tree" EVENT=release TAG=0.1.0 PRERELEASE=false
expect_status "a release whose tag has no changelog section" 1

tree=$(new_tree 0.1.0 0.1.0)
run_block "$tmp/decide.sh" "$tree" EVENT=release TAG=0.1.0 PRERELEASE=
expect_status "a release whose event states no prerelease mark" 1

# Each arm of the mark's compare refuses the mark that disagrees with the tag's suffix and passes the one that agrees.
plain=$(new_tree 0.1.0 0.1.0)
suffixed=$(new_tree 0.1.0-rc.1 0.1.0-rc.1)
run_block "$tmp/decide.sh" "$plain" EVENT=release TAG=0.1.0 PRERELEASE=true
expect_status "a release of 0.1.0 marked as a prerelease" 1
run_block "$tmp/decide.sh" "$suffixed" EVENT=release TAG=0.1.0-rc.1 PRERELEASE=false
expect_status "a release of 0.1.0-rc.1 not marked as a prerelease" 1
run_block "$tmp/decide.sh" "$plain" EVENT=release TAG=0.1.0 PRERELEASE=false
expect_status "a release of 0.1.0 not marked as a prerelease" 0
expect_output "a release of 0.1.0 not marked as a prerelease" push=true
run_block "$tmp/decide.sh" "$suffixed" EVENT=release TAG=0.1.0-rc.1 PRERELEASE=true
expect_status "a release of 0.1.0-rc.1 marked as a prerelease" 0
expect_output "a release of 0.1.0-rc.1 marked as a prerelease" push=true

tree=$(new_tree 0.1.0 0.0.9)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch whose version has no changelog section" 1
tree=$(new_tree 0.1.0 0.1.0)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch whose version has its changelog section" 0
expect_output "a dispatch whose version has its changelog section" push=false

tree=$(new_tree 0.1.0)
printf '## 0.1.0\r\n' > "$tree/docs/site/changelog.md"
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch over a changelog with CRLF line endings" 0
expect_output "a dispatch over a changelog with CRLF line endings" push=false

# Each tree holds its version's section, so the form alone decides the status.
tree=$(new_tree 01.2.3 01.2.3)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 01.2.3" 1
tree=$(new_tree 0.01.0 0.01.0)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.01.0" 1
tree=$(new_tree 0.1.00 0.1.00)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.00" 1
tree=$(new_tree 0.1.0-rc.01 0.1.0-rc.01)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-rc.01" 1
tree=$(new_tree 0.1.0-rc..1 0.1.0-rc..1)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-rc..1" 1
tree=$(new_tree 0.1.0-rc-1 0.1.0-rc-1)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-rc-1" 0
tree=$(new_tree 0.1.0-1-rc 0.1.0-1-rc)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-1-rc" 0

# The job publish requires the archive of each target of the guard's matrix ahead of the tags. The block runs in an
# empty directory beside assets/, since its step takes no working-directory: a block that read the archives by a path
# relative to the directory that holds assets/ would pass there and stop each release.
block publish '~is missing' > "$tmp/archives.sh"
matrix='[{"target":"x86_64-unknown-linux-musl"},{"target":"aarch64-unknown-linux-musl"}]'
archives=$(mktemp -d "$tmp/archives.XXXXXX")
mkdir "$archives/assets" "$archives/workspace"
touch "$archives/assets/phoebis-0.1.0-x86_64-unknown-linux-musl.tar.gz"
run_block "$tmp/archives.sh" "$archives/workspace" RUNNER_TEMP="$archives" VERSION=0.1.0 MATRIX="$matrix"
expect_status "a publish that finds the archive of one target of two" 1
touch "$archives/assets/phoebis-0.1.0-aarch64-unknown-linux-musl.tar.gz"
run_block "$tmp/archives.sh" "$archives/workspace" RUNNER_TEMP="$archives" VERSION=0.1.0 MATRIX="$matrix"
expect_status "a publish that finds the archives of both targets" 0
run_block "$tmp/archives.sh" "$archives/workspace" RUNNER_TEMP="$archives" VERSION=0.1.0 MATRIX=
expect_status "a publish whose step reads no matrix" 1
