#!/usr/bin/env bash
# Takes the run block of one step out of .github/workflows/release.yml as the file holds it and runs it under bash -e
# against a throwaway tree, with the event's values in its environment and a GITHUB_OUTPUT file of its own. The cases
# pin the refusals of the release arm of the guard's step, which no run short of a release reaches, and the changelog
# section check of its other arm, which no run over the real tree can fail, since the real changelog holds the version's
# section. The cases of the version's form pin which versions the guard's step refuses for their form and which it
# admits, where a run over the real tree reads its one version alone. The cases of the job publish pin the checks ahead
# of its tags, which no run short of a release reaches either. A step is selected by its id or by a text of its block,
# so no step needs an id for a case. The yaml module of python3 and yq each read the workflow where the host holds them,
# yq only in the dialect whose strenv the filters read, and a host that holds both reads each block through both.
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
workflow="$here/.github/workflows/release.yml"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL $1" >&2; exit 1; }

# The readers that this host holds. yq is one where it speaks the dialect of github.com/mikefarah/yq, whose strenv the
# filters below read their values through: a jq wrapper of the same name, such as the one that Debian's package
# installs, has no strenv, so it reads nothing here. Where the host holds both, each block is read through both, so a yq
# filter that selects another block or none stops the run on a host whose python3 loads the module too.
arms=
if python3 -I -c 'import yaml' 2> /dev/null; then arms=module; fi
if command -v yq > /dev/null && [ "$(probe=ok yq -n 'strenv(probe)' 2> /dev/null)" = ok ]; then
  arms=${arms:+$arms and }yq
fi
[ -n "$arms" ] || fail "neither the yaml module of python3 nor a yq that reads strenv reads the workflow"

block_module() {
  local job=$1 step=$2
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
}

block_yq() {
  local job=$1 step=$2
  # The values reach yq through the environment, so no text of a selector is read as part of the expression. A step with
  # no run is left out ahead of contains, since the manual does not say what contains answers for a null.
  local filter count
  if [[ $step == "~"* ]]; then
    filter='select(has("run")) | select(.run | contains(strenv(text)))'
  else
    filter='select(has("run") and .id == strenv(step))'
  fi
  count=$(job=$job step=$step text=${step:1} yq "[.jobs[strenv(job)].steps[] | $filter] | length" "$workflow")
  [ "$count" = 1 ] || fail "$workflow: the job $job holds $count run blocks for $step"
  job=$job step=$step text=${step:1} yq ".jobs[strenv(job)].steps[] | $filter | .run" "$workflow"
}

# Prints the entries of on.pull_request.paths, one per line. PyYAML loads the key `on` as the boolean true, so the
# module reads that key, and yq reads the string.
filter_module() {
  python3 -I - "$workflow" <<'PY'
import sys

import yaml

with open(sys.argv[1], encoding="utf-8") as handle:
    print("\n".join(yaml.safe_load(handle)[True]["pull_request"]["paths"]))
PY
}
filter_yq() { yq '.on.pull_request.paths[]' "$workflow"; }

# Prints the run block of one step of a job. The selector is the step's id, or ~<text> for the one run block of the job
# that holds the text. Fails where the job holds no such block or more than one, and where the host holds both readers
# and their texts differ.
block() {
  local job=$1 step=$2 by_module by_yq
  case $arms in
    module) block_module "$job" "$step" ;;
    yq) block_yq "$job" "$step" ;;
    *)
      by_module=$(block_module "$job" "$step")
      by_yq=$(block_yq "$job" "$step")
      [ "$by_module" = "$by_yq" ] || fail "the two readers differ on the block $step of the job $job"
      printf '%s\n' "$by_module"
      ;;
  esac
}

# The two readers take the key `on` by different paths, so where the host holds both, their lists must agree: a reader
# that takes another key or another list stops the run here, as `block` stops it for a step.
filter() {
  local by_module by_yq
  case $arms in
    module) filter_module ;;
    yq) filter_yq ;;
    *)
      by_module=$(filter_module)
      by_yq=$(filter_yq)
      [ "$by_module" = "$by_yq" ] || fail "the two readers differ on the pull request filter of $workflow"
      printf '%s\n' "$by_module"
      ;;
  esac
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

# FAIL <case> where $tmp/block.log holds no line equal to <line>. The log goes to the error stream ahead of the FAIL
# line, since a run on a runner shows nothing else of the block's output.
expect_log() {
  if ! grep -Fqx -- "$2" "$tmp/block.log"; then
    cat "$tmp/block.log" >&2
    fail "$1 printed no line $2"
  fi
}

# The job publish of the version 0.1.0 under the image name that the guard derives from run_block's repository, the hex
# digests of the run's two members, the tags that the job writes for that version and run_commit, the run's commit,
# which the release's tag names. The name holds the registry's host because buildx prints the reference of an absent tag
# in its normalized form, and that form equals the block's own text only for a name with a host.
image=ghcr.io/example-owner/example
amd64_member=1111111111111111111111111111111111111111111111111111111111111111
arm64_member=2222222222222222222222222222222222222222222222222222222222222222
publish_tags="$image:0.1.0
$image:0.1
$image:latest
$image:sha-0123456"
run_commit=0123456789abcdef0123456789abcdef01234567

# Makes the directory of one case of the job publish and prints its path: digests/ with one empty file per member of the
# run's list, named by the member's hex digest, registry/ in the layout that the stand-in for docker reads, with the two
# members, an empty tags/ and no tag, and assets/, which is empty. It also writes github/ in the layout that the
# stand-in for gh reads, with the release and its tag as published: release.json as
# {"draft":false,"prerelease":false,"tag_name":"0.1.0"} and tag.json with the run's commit.
new_publish_case() {
  local dir
  dir=$(mktemp -d "$tmp/publish.XXXXXX")
  mkdir -p "$dir/digests" "$dir/registry/members" "$dir/registry/tags" "$dir/assets" "$dir/github"
  touch "$dir/digests/$amd64_member" "$dir/digests/$arm64_member"
  echo '{"architecture":"amd64","os":"linux"}' > "$dir/registry/members/$amd64_member"
  echo '{"architecture":"arm64","os":"linux"}' > "$dir/registry/members/$arm64_member"
  echo '{"draft":false,"prerelease":false,"tag_name":"0.1.0"}' > "$dir/github/release.json"
  echo "{\"sha\":\"$run_commit\"}" > "$dir/github/tag.json"
  echo "$dir"
}

# Copies registry/tags to tags.before, then runs the block of the step that writes the tags inside <case-dir>/digests
# through run_block, with the stand-ins' directory in front of PATH, RUNNER_TEMP=<case-dir>,
# FAKE_REGISTRY=<case-dir>/registry, IMAGE=ghcr.io/example-owner/example, VERSION=0.1.0, the TAGS of that version,
# FAKE_GITHUB=<case-dir>/github, an invented GH_TOKEN, RELEASE_ID=1, EVENT_TAG=0.1.0, EVENT_PRERELEASE=false,
# GITHUB_SHA=<the run's commit> and each NAME=value. Ends with FAIL ahead of the block where a stand-in of
# scripts/tests/release-workflow-bin is missing or not executable, since the shell's search would skip such a file and
# the block would call another docker or gh.
run_tag_step() {
  local dir=$1 name
  shift
  for name in docker gh; do
    [ -x "$here/scripts/tests/release-workflow-bin/$name" ] \
      || fail "the stand-in for $name is missing or not executable"
  done
  cp -R "$dir/registry/tags" "$dir/tags.before"
  run_block "$tmp/tags.sh" "$dir/digests" PATH="$here/scripts/tests/release-workflow-bin:$PATH" RUNNER_TEMP="$dir" \
    FAKE_REGISTRY="$dir/registry" IMAGE="$image" VERSION=0.1.0 TAGS="$publish_tags" FAKE_GITHUB="$dir/github" \
    GH_TOKEN=invented-token RELEASE_ID=1 EVENT_TAG=0.1.0 EVENT_PRERELEASE=false GITHUB_SHA="$run_commit" "$@"
}

# FAIL <case> where registry/tags differs from tags.before.
expect_tags_unmoved() {
  diff -r "$2/tags.before" "$2/registry/tags" > /dev/null || fail "$1 moved the tags"
}

# FAIL <case> where a tag of TAGS has no file with the run's two members.
expect_tags_written() {
  local tag members
  while IFS= read -r tag; do
    members=$(jq -c '[.manifests[].digest] | sort' "$2/registry/tags/${tag##*:}" 2> /dev/null) || members=
    [ "$members" = "[\"sha256:$amd64_member\",\"sha256:$arm64_member\"]" ] \
      || fail "$1 left the tag ${tag##*:} without the run's two members"
  done <<< "$publish_tags"
}

# A literal path of the filter that names no file starts no run, so no run shows it. A line with a glob character is
# left to its pattern. An empty list is a failure of the read: the check would pass over nothing.
paths=$(filter)
[ -n "$paths" ] || fail "the pull request filter of $workflow holds no path"
while IFS= read -r path; do
  case $path in *[*?[]*) continue ;; esac
  [ -f "$here/$path" ] || fail "the pull request filter of $workflow names $path, and the tree holds no such file"
done <<< "$paths"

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
tree=$(new_tree 0.1.0-rc+1 0.1.0-rc+1)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-rc+1" 1
tree=$(new_tree 0a1.0 0a1.0)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0a1.0" 1
tree=$(new_tree 0.1a0 0.1a0)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1a0" 1
tree=$(new_tree 0.1.0-rc-1 0.1.0-rc-1)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-rc-1" 0
tree=$(new_tree 0.1.0-1-rc 0.1.0-1-rc)
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of 0.1.0-1-rc" 0

# The publish job writes the version as an image tag, which holds 128 bytes at most. Each stop of the step ends with
# status 1, so the case of 129 bytes reads the length's own line too.
printf -v letters '%*s' 122 ''
letters=${letters// /a}
tree=$(new_tree "0.1.0-${letters}a" "0.1.0-${letters}a")
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of a version of 129 bytes" 1
expect_log "a dispatch of a version of 129 bytes" \
  "Cargo.toml states a version of more than 128 bytes, which an image tag cannot hold"
tree=$(new_tree "0.1.0-$letters" "0.1.0-$letters")
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch of a version of 128 bytes" 0

tree=$(new_tree 0.1.0 0.1.0)
printf '[workspace.package]\r\nversion = "0.1.0"\r\n' > "$tree/Cargo.toml"
run_block "$tmp/decide.sh" "$tree" EVENT=workflow_dispatch
expect_status "a dispatch over a Cargo.toml with CRLF line endings" 0
expect_output "a dispatch over a Cargo.toml with CRLF line endings" version=0.1.0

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

# The version's tag stays on the list its release made. The fake's own create writes a tag that the registry holds
# ahead of the run, so the cases hold no second form of a list.
block publish '~imagetools create' > "$tmp/tags.sh"
fake="$here/scripts/tests/release-workflow-bin/docker"
other_amd64=3333333333333333333333333333333333333333333333333333333333333333
other_arm64=4444444444444444444444444444444444444444444444444444444444444444

dir=$(new_publish_case)
echo '{"architecture":"amd64","os":"linux"}' > "$dir/registry/members/$other_amd64"
echo '{"architecture":"arm64","os":"linux"}' > "$dir/registry/members/$other_arm64"
FAKE_REGISTRY="$dir/registry" "$fake" buildx imagetools create -t "$image:0.1.0" \
  "$image@sha256:$other_amd64" "$image@sha256:$other_arm64"
run_tag_step "$dir"
expect_status "a publish whose version tag holds other members" 1
expect_tags_unmoved "a publish whose version tag holds other members" "$dir"

dir=$(new_publish_case)
run_tag_step "$dir"
expect_status "a publish with no version tag in the registry" 0
expect_tags_written "a publish with no version tag in the registry" "$dir"
# A registry names a list by the sha256 of its bytes.
held=$(sha256sum < "$dir/registry/tags/0.1.0")
expect_output "a publish with no version tag in the registry" "digest=sha256:${held%% *}"
dir=$(new_publish_case)
FAKE_REGISTRY="$dir/registry" "$fake" buildx imagetools create -t "$image:0.1.0" \
  "$image@sha256:$amd64_member" "$image@sha256:$arm64_member"
run_tag_step "$dir"
expect_status "a publish whose version tag holds the run's own members" 0
expect_tags_written "a publish whose version tag holds the run's own members" "$dir"

dir=$(new_publish_case)
echo '{"architecture":"amd64","os":"linux"}' > "$dir/registry/members/$other_amd64"
echo '{"architecture":"arm64","os":"linux"}' > "$dir/registry/members/$other_arm64"
FAKE_REGISTRY="$dir/registry" "$fake" buildx imagetools create -t "$image:0.1.0" \
  "$image@sha256:$other_amd64" "$image@sha256:$other_arm64"
touch "$dir/registry/fail-read"
run_tag_step "$dir"
expect_status "a publish whose read of the version tag fails" 1
expect_tags_unmoved "a publish whose read of the version tag fails" "$dir"

# The release and its tag can change while the run builds, so the job reads both again directly ahead of the tags. The
# case "a publish with no version tag in the registry" above has each answer as published, and each case below changes
# one answer, so that its own stop alone can end it.
dir=$(new_publish_case)
rm "$dir/github/release.json"
run_tag_step "$dir"
expect_status "a publish whose release is gone" 1
expect_tags_unmoved "a publish whose release is gone" "$dir"

dir=$(new_publish_case)
echo '{"draft":true,"prerelease":false,"tag_name":"0.1.0"}' > "$dir/github/release.json"
run_tag_step "$dir"
expect_status "a publish whose release is a draft again" 1
expect_tags_unmoved "a publish whose release is a draft again" "$dir"

dir=$(new_publish_case)
echo '{"draft":false,"prerelease":false,"tag_name":"0.2.0"}' > "$dir/github/release.json"
run_tag_step "$dir"
expect_status "a publish whose release names another tag" 1
expect_tags_unmoved "a publish whose release names another tag" "$dir"

dir=$(new_publish_case)
echo '{"draft":false,"prerelease":true,"tag_name":"0.1.0"}' > "$dir/github/release.json"
run_tag_step "$dir"
expect_status "a publish whose release is marked again" 1
expect_tags_unmoved "a publish whose release is marked again" "$dir"

dir=$(new_publish_case)
echo '{"sha":"fedcba9876543210fedcba9876543210fedcba98"}' > "$dir/github/tag.json"
run_tag_step "$dir"
expect_status "a publish whose tag names another commit" 1
expect_tags_unmoved "a publish whose tag names another commit" "$dir"

dir=$(new_publish_case)
rm "$dir/github/tag.json"
run_tag_step "$dir"
expect_status "a publish whose tag is gone" 1
expect_tags_unmoved "a publish whose tag is gone" "$dir"

echo "release-workflow: ok (${arms/module/python3 yaml})"
