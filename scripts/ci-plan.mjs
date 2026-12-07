#!/usr/bin/env node
// CI planner (#535). Run by the `plan` job of each gated workflow. It decides two things for one suite:
//   run         false skips the suite's job (draft PR for a heavy suite, or a PR title/body edit that
//               leaves the base alone: that head was already tested). The job then posts no result
//               under its real check name (see check_suffix below).
//   unaffected  true when every file the PR changes is inert for the suite (matches an "inert" glob and no
//               "exclude" glob in .github/ci-plan.json).
//               The job still runs under its real check name, skips its steps and reports success.
// Pushes, tags and dispatches always get the full suite. Anything unexpected also falls back to the full
// suite: an unreadable diff, an empty diff, or an error here (the workflow runs the suite when this job fails).
import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = path.resolve(fileURLToPath(new URL('..', import.meta.url)));

/** Glob to RegExp for repo-relative POSIX paths: `**` spans directories, `*` and `?` stay within one segment. */
export function globToRegExp(glob) {
  let source = '';
  for (let i = 0; i < glob.length; i += 1) {
    const char = glob[i];
    if (char === '*' && glob[i + 1] === '*') {
      const slash = glob[i + 2] === '/';
      source += slash ? '(?:.*/)?' : '.*';
      i += slash ? 2 : 1;
    } else if (char === '*') {
      source += '[^/]*';
    } else if (char === '?') {
      source += '[^/]';
    } else {
      source += char.replace(/[.+^${}()|[\]\\]/g, '\\$&');
    }
  }
  return new RegExp(`^${source}$`);
}

export function validateConfig(config) {
  if (config?.version !== 1 || typeof config.suites !== 'object' || config.suites === null) {
    throw new Error('ci-plan config: expected {"version": 1, "suites": {...}}');
  }
  const badGlobs = (globs) => !Array.isArray(globs) ||
    globs.some((glob) => typeof glob !== 'string' || !glob || glob.startsWith('/') || glob.includes('\\'));
  for (const [name, suite] of Object.entries(config.suites)) {
    if (typeof suite.drafts !== 'boolean' || badGlobs(suite.inert) || badGlobs(suite.exclude ?? [])) {
      throw new Error(`ci-plan config: suite ${name} needs "drafts" (boolean), "inert" and optional "exclude" (relative globs)`);
    }
  }
  return config;
}

/**
 * False for a path that may check out on Linux but not on Windows or macOS (reserved characters, a trailing dot
 * or space, a reserved device name, control characters). An unaffected suite runs on ubuntu, so such a path must
 * get the real runner instead of a stand-in.
 */
export function isPortablePath(file) {
  return file.split('/').every((part) => part.length > 0 &&
    !/[<>:"|?*\\\x00-\x1f]/.test(part) && !/[. ]$/.test(part) &&
    !/^(con|prn|aux|nul|conin\$|conout\$|com[0-9¹²³]|lpt[0-9¹²³])(\..*)?$/i.test(part));
}

const REGULAR_FILE = /^100(644|755)$/;

/**
 * One change: {path, status, oldMode, newMode} from `git diff --raw`, or a bare path string (tests), which means an
 * in-place edit of a regular file.
 */
function entry(change) {
  return typeof change === 'string' ? { path: change, status: 'M', oldMode: '100644', newMode: '100644' } : change;
}

/**
 * Only an in-place content edit of an existing regular file can be inert. Adding, deleting or renaming a file
 * changes the tracked inventory, which Rust tests resolve citations against (git ls-files); a mode change, a
 * symlink or a gitlink changes what a checkout produces.
 */
export function isContentEdit(change) {
  const { status, oldMode, newMode } = entry(change);
  return status === 'M' && REGULAR_FILE.test(oldMode) && oldMode === newMode;
}

/**
 * True when the change can't alter the suite's result: an in-place edit of a regular file whose path matches an
 * inert glob and no exclude glob, and that every runner OS can check out.
 */
export function isInert(change, settings) {
  const { path: file } = entry(change);
  const matches = (globs) => (globs ?? []).some((glob) => globToRegExp(glob).test(file));
  return isContentEdit(change) && isPortablePath(file) && !NEVER_INERT.some((pattern) => pattern.test(file)) &&
    matches(settings.inert) && !matches(settings.exclude);
}

// Whatever the config says: workflows and the planner itself decide what CI tests, so changing them runs everything.
const NEVER_INERT = [globToRegExp('.github/**'), globToRegExp('scripts/ci-plan*')];

/**
 * Pure decision. `changedFiles` is the PR's changes (see entry()), or null when unknown.
 * Returns {run, unaffected, reason}.
 */
export function plan({ eventName, event, suite, config, changedFiles }) {
  const settings = validateConfig(config).suites[suite];
  if (!settings) throw new Error(`ci-plan config has no suite named ${suite}`);
  const full = (reason) => ({ run: true, unaffected: false, reason });
  if (eventName !== 'pull_request') return full(`${eventName} event: full suite`);
  const pr = event?.pull_request;
  if (!pr) return full('pull_request event without a pull_request payload: full suite');
  if (event.action === 'edited' && !event.changes?.base) {
    return { run: false, unaffected: false,
             reason: 'PR title or body edited, base unchanged: this head was already tested, nothing to rerun' };
  }
  if (pr.draft === true && !settings.drafts) {
    return { run: false, unaffected: false,
             reason: 'draft PR: this suite runs once the PR is ready for review' };
  }
  if (!Array.isArray(changedFiles) || changedFiles.length === 0) {
    return full('changed files unknown or empty: full suite');
  }
  const affecting = changedFiles.filter((file) => !isInert(file, settings));
  if (affecting.length === 0) {
    return { run: true, unaffected: true,
             reason: `all ${changedFiles.length} change(s) are in-place edits of inert paths (${settings.inert.join(', ')}; ` +
                     `except ${(settings.exclude ?? []).join(', ') || 'nothing'})` };
  }
  const examples = affecting.slice(0, 3).map((change) => `${entry(change).path} (${entry(change).status})`);
  return full(`${affecting.length} change(s) can affect this suite, e.g. ${examples.join(', ')}`);
}

/** Parses `git diff --raw -z --no-renames`: ":<old mode> <new mode> <old sha> <new sha> <status>\0<path>\0" per change. */
export function parseRawDiff(out) {
  const fields = out.split('\0');
  const changes = [];
  for (let i = 0; i + 1 < fields.length; i += 2) {
    const header = fields[i].match(/^:(\d{6}) (\d{6}) [0-9a-f]+ [0-9a-f]+ ([A-Z])\d*$/);
    if (!header || !fields[i + 1]) throw new Error(`unexpected git diff --raw record: ${JSON.stringify(fields[i])}`);
    changes.push({ path: fields[i + 1], status: header[3], oldMode: header[1], newMode: header[2] });
  }
  // A header without its path means truncated output: refuse rather than decide on part of the diff.
  // Complete output is pairs of NUL-terminated fields, so splitting leaves an odd count ending in ''.
  if (fields.length % 2 === 0 || fields[fields.length - 1] !== '') throw new Error('truncated git diff --raw output');
  return changes;
}

/** The PR's changes relative to its base: the merge commit actions/checkout makes for pull_request runs, against its first parent. */
export function readChangedFiles(headSha, cwd = REPO_ROOT) {
  const options = { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true };
  try {
    // Only GitHub's PR merge commit (second parent = the PR head) has the PR base as its first parent. On any other
    // checkout, including a PR head that is itself a merge, HEAD^1 is not the base, so let the full suite run.
    const secondParent = execFileSync('git', ['rev-parse', '--verify', '--quiet', 'HEAD^2'], options).trim();
    if (!headSha || secondParent !== headSha) return null;
    return parseRawDiff(execFileSync('git', ['diff', '--raw', '--no-renames', '--no-abbrev', '-z', 'HEAD^1', 'HEAD'], options));
  } catch {
    return null;
  }
}

function parseArgs(argv) {
  const args = { config: path.join(REPO_ROOT, '.github', 'ci-plan.json') };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === '--suite') args.suite = argv[++i];
    else if (argv[i] === '--config') args.config = argv[++i];
    else throw new Error(`unknown argument ${argv[i]}`);
  }
  if (!args.suite) throw new Error('usage: node scripts/ci-plan.mjs --suite <name> [--config <path>]');
  return args;
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const config = JSON.parse(readFileSync(args.config, 'utf8'));
  const eventName = process.env.GITHUB_EVENT_NAME ?? '';
  const event = process.env.GITHUB_EVENT_PATH ? JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8')) : {};
  const changedFiles = eventName === 'pull_request' ? readChangedFiles(event?.pull_request?.head?.sha) : null;
  const decision = plan({ eventName, event, suite: args.suite, config, changedFiles });
  const reason = decision.reason.replace(/[\r\n]+/g, ' ');
  const lines = [`run=${decision.run}`, `unaffected=${decision.unaffected}`, `reason=${reason}`,
                 // Always empty. Gated jobs append it to their check name: GitHub evaluates a job name only when
                 // the job runs, so a skipped job posts the raw template, never the real name, and cannot shadow a
                 // real result for the same commit.
                 'check_suffix='];
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `${lines.join('\n')}\n`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY,
      `### CI plan: ${args.suite}\n\n- run: ${decision.run}\n- unaffected by this diff: ${decision.unaffected}\n- why: ${reason}\n` +
      (changedFiles ? `- changed files: ${changedFiles.length}\n` : ''));
  }
  console.log(JSON.stringify({ suite: args.suite, ...decision, changed_files: changedFiles?.length ?? null }));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main();
}
