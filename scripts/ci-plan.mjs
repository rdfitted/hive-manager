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
    !/^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i.test(part));
}

/** True when `file` can't change the suite's result: it matches an inert glob and no exclude glob. */
export function isInert(file, settings) {
  const matches = (globs) => (globs ?? []).some((glob) => globToRegExp(glob).test(file));
  return isPortablePath(file) && matches(settings.inert) && !matches(settings.exclude);
}

/**
 * Pure decision. `changedFiles` is the PR's file list (old and new paths), or null when unknown.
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
             reason: `all ${changedFiles.length} changed file(s) match this suite's inert paths (${settings.inert.join(', ')}; ` +
                     `except ${(settings.exclude ?? []).join(', ') || 'nothing'})` };
  }
  return full(`${affecting.length} changed file(s) can affect this suite, e.g. ${affecting.slice(0, 3).join(', ')}`);
}

/** The PR's changes relative to its base: the merge commit actions/checkout makes for pull_request runs, against its first parent. */
export function readChangedFiles(cwd = REPO_ROOT) {
  const options = { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true };
  try {
    // Only a merge commit's first parent is the PR base. On any other checkout (a head SHA, say) HEAD^1 is just
    // the previous commit, so give up and let the full suite run.
    execFileSync('git', ['rev-parse', '--verify', '--quiet', 'HEAD^2'], options);
    const out = execFileSync('git', ['diff', '--no-renames', '--name-only', '-z', 'HEAD^1', 'HEAD'], options);
    return out.split('\0').filter(Boolean);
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
  const changedFiles = eventName === 'pull_request' ? readChangedFiles() : null;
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
