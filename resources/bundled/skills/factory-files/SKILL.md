---
name: factory-files
description: Create and edit file-based Warp software factory definitions in a tree rooted at factory.yaml. Use for Factory objects such as blueprints, workers, automations, runners, model routers, scorers, benchmarks, and webhooks, for shared component imports and skill references, and for Factory file diagnostics. Do not use for agent-definition Markdown that belongs to another tool, for a tree with no factory.yaml, or to operate a live Factory through Factory MCP.
---

# Factory Files

A software factory can be defined by files in a repository. This skill covers
authoring and editing those files, and validating them before you open a pull
request.

warp-server owns the format. It publishes the schema for each version it
supports and validates a tree with the same parser the apply path uses. This
skill carries no copy of the format: a copy ships inside a Warp release, goes
stale against the server, and then reports confident, wrong diagnostics. When
the server cannot be reached, the answer is that the tree was not checked.

Use this skill for repository files. It is not the skill for operating a live
factory: use `factory-mcp` to send work to a factory, inspect task status, or
pull a task down locally. Playbooks under a factory's own `skills/` directories
tell that factory's agents how to do their job; editing one is a prompt change,
not a schema change, so this skill's rules do not apply to their contents,
except for skill reference files (see "Reference skills from another repository").

## Locate the Factory root
Every Factory tree is rooted at the directory containing `factory.yaml`. All
paths below are relative to that root. A repository may register a
subdirectory as the root, so find `factory.yaml` rather than assuming the
repository root. Do not follow symlinks while looking: the server parses the
repository tree, where a symlink is stored as its target path rather than its
target's content.

If there is no `factory.yaml`, this is not a Factory tree and nothing here
applies. `agents/<name>/agent.md` and similar paths are also used by other
agent tooling; stop and say so rather than imposing this schema on them.

```
factory.yaml                        required, exactly one
imports/<label>.yaml or .yml        shared component selections
stages/**/*.md                      conventional location for local blueprint prompts
workers/<name>/worker.md            worker in the workers layout
workers/<name>/skills/<file>.yaml   skill reference for that worker
agents/<name>/agent.md              agent in the legacy agents layout
agents/<name>/skills/<file>.yaml    skill reference for that agent
automations/<name>/automation.md    optional
runners/<name>.yaml                 optional
router.yaml                         optional Factory-wide model router
routers/<name>.yaml                 optional named model router
scorers/<name>/scorer.md            optional; Markdown body is the rubric
benchmarks/<name>/suite.yaml         optional; benchmark suite manifest
benchmarks/<name>/tasks/<name>.yaml  optional; benchmark suite task
webhooks/<name>.yaml                optional; custom webhook sources
skills/**                           skills every agent in the factory can use
skills/<file>.yaml                  optional; skill references for every agent
self-improvement/agent.md           optional self-improvement worker
```

Choose `workers/` or `agents/`; do not mix them in one Factory tree. The
`workers/` layout also accepts `workers/<name>/agent.md`. Worker names come
from the path, so renaming a worker means moving its directory.

Author a local blueprint under `blueprint:` in `factory.yaml`. A customer-hosted
shared source defines blueprints at `blueprints/<name>/blueprint.yaml` with
prompt Markdown under `blueprints/<name>/stages/`. The validator collects these
paths, plus a root-level `blueprint.yaml` if present; collecting a file does not
make it a substitute for the `blueprint:` field in the Factory tree. Import a
shared blueprint through `imports/<label>.yaml` and reference the selected
Factory object from `factory.yaml`.

In authored YAML, reference a customer-hosted shared component as
`<alias>/<name>`. For example, write `extends: shared/linux`
or `runner: shared/linux` when `imports/shared.yaml` selects the `linux`
runner.

`automations/<name>.md` is a legacy flat form the parser still accepts. Create
the directory form; when editing an existing flat file, leave it where it is
unless the user asks you to normalize the tree.

## Before you edit
1. Read the files you are about to change, plus `factory.yaml`, so you can see
   what is inherited and what is overridden.
2. Preserve fields and Markdown bodies you were not asked to change. The body
   after an Agent's or Automation's closing `---` fence is its prompt; a
   Scorer's body is its rubric. Never fold either into frontmatter.
3. Prefer the smallest edit that satisfies the request.

## Author against the server's schema
Read the tree's `schemaVersion` from `factory.yaml`; a tree that omits it is
`v1alpha1`. Then fetch the schema for that version:

```bash
curl -s https://app.warp.dev/api/v1/factory-files/schemas
curl -s https://app.warp.dev/api/v1/factory-files/schemas/<schemaVersion>
```

The registry lists the versions the server supports. The version endpoint
returns every document describing one version, keyed by file name:
for example, `factory.schema.json` for `factory.yaml` and `import.schema.json`
for a shared component import. Both endpoints are
unauthenticated. They are exact for the version they describe: an unknown
field is an error, and each enumerated value is one the server accepts today.

If the server does not publish the declared version, stop. Do not measure the
tree against a version it does not claim to be, and never lower
`schemaVersion` to make a check pass.

Read `references/examples.md` for worked examples and `references/scorers.md`
before writing or changing a Scorer. Use the fetched schema for field definitions.

## Validate before opening a pull request
Run the bundled validator with Python 3.8 or newer, using the host's command
(`python3`, `python`, or `py -3`). Quote both paths because an app-bundle path
can contain spaces.

```bash
python3 "{{skill_dir}}/scripts/validate_factory_files.py" "<factory-root>"
```

It selects the tree's resource files and submits them to the server, which runs
the real parser. Add `--json` for machine-readable output and `--server-root
<url>`, or `WARP_SERVER_ROOT` (or `WARP_SERVER_ROOT_URL`, the name an Oz
sandbox exports), to point at a local, staging, or self-hosted server. Use only
a trusted server when forwarding credentials. Without `--factory-uid`, no
credential is required. The validator forwards `WARP_API_KEY` if present and
drops it for a single retry if the server answers with HTTP 401 or 403.

For a registered Factory whose tree uses customer-hosted `imports/*.yaml` or
`imports/*.yml`, pass `--factory-uid <uid>` with `WARP_API_KEY` set to a token
that has read access to that Factory. This dry run uses the Factory's server
context to resolve shared components and does not save or apply changes. A
missing or rejected key produces exit `2`, with no unauthenticated retry.
Without a Factory UID, the validator cannot resolve imported blueprints or
staffing and warns when it finds import files.

The exit code distinguishes three outcomes, and so must you:

- `0` the server checked the tree and found no problem.
- `1` the server checked the tree and reported diagnostics. Fix every one and
  re-run until it is clean.
- `2` the tree was **not** checked. This is not a pass and not a failure; it
  says nothing about the files at all.

### Never imply a check that did not happen
On exit `2`, say plainly that validation did not run and why. Do not describe
the files as valid, correct, or ready, and do not substitute your own reading
of the schema for a verdict. If you cannot reach a server and the change
matters, say so and let the user decide.

On exit `0`, repeat the sentence the validator prints rather than paraphrasing
it into something stronger. A pass means the parser and the state-independent
checks agreed; it does not mean the tree will apply.

Even if shared component checks ran, the dry run does not prove that the plan
will apply. Model IDs, environment IDs, secret names, runner names, Scorer model
IDs, MCP server IDs, integration availability, and the values of Linear and
Slack name aliases still need apply-time checks. Report deferred resolutions
and whether the server ran shared component checks.

If no Python 3 interpreter is available, do not install one or claim the tree
was validated without the user's approval. Check the changed document against
the fetched schema by hand and report that automated validation was
unavailable.

When the Factory is already registered, a server plan remains the strongest
available check. See `references/validation.md` for diagnostic codes and how to
read them.

## Rules that are easy to get wrong
- A tree that declares its own staff needs exactly one foreman. In the legacy
  agent layout, `agentType: FOREMAN` is canonical and `MAIN` is an alias. A
  blueprint can also staff the Factory with imported workers.
- `model` and `harness` are mutually exclusive everywhere. `model: <id>` is
  shorthand for the Oz harness.
- `agentDefaults` must declare one of them; agents and automations may declare
  neither and inherit.
- Declaring `secrets` or `mcpServers` at agent or automation level replaces the
  inherited value; it does not merge.
- An automation needs at least one trigger, and every trigger needs `provider`
  and `event`.
- A `schedule.cron_fired` trigger needs either an inline `schedule.cron` or a
  non-empty `filter.schedule_ids`, and never both.
- Linux runners require `platform.linux.dockerImage`. A runner with no
  `platform` section defaults to Linux and will fail for that reason.
- Trigger filter keys depend on the `(provider, event)` pair. Some fields have
  a friendlier authoring spelling that the server rewrites for you: GitHub
  `baseBranches` and `prNumbers`, Linear `teams`, `projects`, `states` and
  `issues`, and Slack `channels`, `users` and `itemUsers`. Each stands in for
  its canonical key, and declaring both is an error. The Linear and Slack ones
  name objects the server looks up at apply time, so they take a plain list of
  names rather than an `in`/`not_in` matcher.
- When creating automations, recommend non-empty inclusive scope filters to
  focus on intended work and avoid noisy, unnecessary agent runs and resource
  use from unrelated activity: GitHub `labels` for events that support labels,
  Linear `teams` (or `team_ids`), Jira `project_keys`, and Microsoft Teams
  `team_ids`. Follow the event's schema, ask if scope is unclear, and confirm
  intentional broad matching; these recommendations do not block saving.
- A webhook never carries secret material. `secretName` is required in every
  `authMode` and names an existing managed secret; the server does not generate
  a secret for a file-declared source, because nothing could then read it back
  to configure the sender.
- `signatureScheme` is required when `authMode: signature` and rejected
  otherwise.
- `authMode` and `signatureScheme` cannot be changed on an existing source.
  Changing either means deleting the file and adding a new one under a
  different name.
- A webhook subscription's `filter.webhook_ids` takes source UIDs the server
  assigned, not the file names declared here.

## Reference skills from another repository
A `.yaml` or `.yml` file directly in `skills/` (every worker),
`workers/<name>/skills/`, or `agents/<name>/skills/` (that declared worker)
loads selected skills from another repository. YAML deeper inside a skill
folder belongs to that skill.
`skill_reference.schema.json` has the exact rules.

```yaml
# skills/shared.yaml
source: github.com:acme/shared-skills@v1.4.0
include:
  - safe-secrets          # a skill name, searched in the standard skill folders
  - skills/release-notes  # a path to a skill folder or its SKILL.md
  - "frontend/*"          # a glob; `*` stays in one path segment, `**` crosses them
exclude:
  - "legacy-*"
```

- `source` is `[<host>:]<owner>/<repo>[@<ref>]`, with host `github.com`,
  `gitlab.com` or `dev.azure.com`, or a mapping with `owner`, `repo`, and
  optional `codeForge` and `ref`. A ref containing `@` needs the mapping form.
- The forge (host or `codeForge`) may be omitted only when the Factory has
  exactly one code forge, and must be one of the Factory's code forges.
- A 40-character lowercase hex `ref` pins a commit; 64-character SHAs are
  rejected. Any other ref is a branch or tag, and the branch wins. Without a
  `ref`, each run uses the latest commit on the default branch.
- Quote entries that start with `*`. Paths can't start with `/` or contain
  `..`; `./SKILL.md` selects a skill at the repository root. The same literal
  skill name twice at one level is an error.
- Public source repositories work as they are. A private one must be attached
  in `repositories`; `deferred: true` attaches it without preparing it for
  every run.

For each agent, the first skill with a given name wins: the agent's skill
folders, its reference files, the Factory's skill folders, then the Factory's
reference files. A reference that doesn't resolve never fails a run; its
skills are skipped with a warning.

## Do not add a local copy of the format
It is tempting to bundle the schema, or to reimplement a few checks here so
authoring works offline. Both have been tried and removed. A copy inside a Warp
release is routinely older than the server it is used against, and a stale copy
does not fail quietly: it reports a valid field as unknown, and an agent trying
to get to a clean run deletes working configuration to satisfy it. That has
already happened once, to Linear and Slack trigger aliases the server accepts.

Reporting that a tree was not checked costs a little. Reporting the wrong
answer costs correct configuration. Fetch the format when you need it; say
nothing when you cannot.
