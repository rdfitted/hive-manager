import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { globToRegExp, isInert, plan, validateConfig } from './ci-plan.mjs';

const config = JSON.parse(readFileSync(new URL('../.github/ci-plan.json', import.meta.url), 'utf8'));
const pr = (overrides = {}, action = 'synchronize') => ({ action, pull_request: { draft: false, ...overrides } });
const decide = (args) => plan({ config, suite: 'rust', eventName: 'pull_request', changedFiles: ['src-tauri/src/lib.rs'], ...args });

test('globs: ** spans directories, * stays in one segment', () => {
  assert.ok(globToRegExp('docs/**').test('docs/a/b.md'));
  assert.ok(globToRegExp('docs/**').test('docs/x.png'));
  assert.ok(!globToRegExp('docs/**').test('src/docs/x.md'));
  assert.ok(globToRegExp('*.md').test('README.md'));
  assert.ok(!globToRegExp('*.md').test('roles/queen.md'));
  assert.ok(!globToRegExp('*.md').test('tools/role-contracts/README.md'));
  assert.ok(globToRegExp('**/*.md').test('a.md'));
  assert.ok(globToRegExp('**/*.md').test('a/b/c.md'));
  assert.ok(!globToRegExp('a.b').test('aXb'));
});

test('pushes, tags and dispatches always run the full suite', () => {
  for (const eventName of ['push', 'workflow_dispatch', 'merge_group']) {
    assert.deepEqual({ ...decide({ eventName, event: {}, changedFiles: ['docs/x.md'] }), reason: '' },
      { run: true, unaffected: false, reason: '' });
  }
});

test('a ready PR that touches code runs the full suite', () => {
  const result = decide({ event: pr() });
  assert.equal(result.run, true);
  assert.equal(result.unaffected, false);
  for (const action of ['opened', 'reopened', 'ready_for_review']) {
    assert.equal(decide({ event: pr({}, action) }).unaffected, false);
  }
});

test('a draft PR skips heavy suites and runs light ones', () => {
  assert.equal(decide({ event: pr({ draft: true }) }).run, false);
  assert.equal(decide({ event: pr({ draft: true }), suite: 'frontend' }).run, true);
  assert.equal(decide({ event: pr({ draft: true }), suite: 'frontend' }).unaffected, false);
});

test('a title or body edit without a base change reruns nothing, a base change reruns everything', () => {
  assert.equal(decide({ event: pr({}, 'edited') }).run, false);
  assert.equal(decide({ event: { ...pr({}, 'edited'), changes: { body: { from: 'x' } } } }).run, false);
  assert.equal(decide({ event: pr({}, 'edited'), suite: 'frontend' }).run, false);
  const retarget = { ...pr({}, 'edited'), changes: { base: { ref: { from: 'staging' } } } };
  assert.deepEqual([decide({ event: retarget }).run, decide({ event: retarget }).unaffected], [true, false]);
});

test('a docs-only diff runs the job but marks the suite unaffected', () => {
  const result = decide({ event: pr(), changedFiles: ['docs/render-check.md', 'README.md', 'docs/images/a.png'] });
  assert.deepEqual([result.run, result.unaffected], [true, true]);
});

test('one affecting file, an embedded markdown file or a renamed-out path forces the full suite', () => {
  for (const changedFiles of [
    ['docs/x.md', 'src-tauri/src/lib.rs'],
    ['roles/queen.md'],
    ['tools/role-contracts/README.md'],
    ['.github/ci-plan.json'],
    ['scripts/ci-plan.mjs'],
    ['src-tauri/src/old.rs', 'docs/old.rs'],
  ]) {
    assert.equal(decide({ event: pr(), changedFiles }).unaffected, false, changedFiles.join(','));
  }
});

test('docs that Rust tests embed or read are never inert', () => {
  for (const suite of ['rust', 'macos', 'render', 'frontend']) {
    for (const file of ['docs/wiki-starter/engineering/quality-gates.md', 'docs/wiki-starter/index.md',
                        'docs/pty-submit-sweep.md', 'docs/judgment-two-sided-qa.md']) {
      assert.equal(decide({ suite, event: pr(), changedFiles: [file] }).unaffected, false, `${suite}: ${file}`);
    }
  }
});

test('a docs path that Windows or macOS cannot check out gets the real runner', () => {
  for (const file of ['docs/notes:december.md', 'docs/a?.md', 'docs/trailing.', 'docs/con.md', 'docs/x\u0001.md', 'NUL.md']) {
    assert.equal(decide({ event: pr(), changedFiles: [file] }).unaffected, false, file);
  }
  assert.equal(decide({ event: pr(), changedFiles: ['docs/console.md', 'docs/a.b.md'] }).unaffected, true);
});

test('exclude globs are validated and override inert ones', () => {
  assert.throws(() => validateConfig({ version: 1, suites: { a: { drafts: true, inert: [], exclude: 'docs' } } }));
  assert.equal(isInert('docs/a.md', { inert: ['docs/**'], exclude: ['docs/a.md'] }), false);
  assert.equal(isInert('docs/b.md', { inert: ['docs/**'], exclude: ['docs/a.md'] }), true);
  assert.equal(isInert('docs/b.md', { inert: ['docs/**'] }), true);
});

test('an unknown or empty diff runs the full suite', () => {
  for (const changedFiles of [null, [], undefined]) {
    const result = decide({ event: pr(), changedFiles });
    assert.deepEqual([result.run, result.unaffected], [true, false]);
  }
  assert.equal(decide({ event: {} }).unaffected, false);
});

test('config is validated and unknown suites fail loudly', () => {
  assert.throws(() => validateConfig({ version: 2, suites: {} }));
  assert.throws(() => validateConfig({ version: 1, suites: { a: { drafts: 'no', inert: [] } } }));
  assert.throws(() => validateConfig({ version: 1, suites: { a: { drafts: true, inert: ['/abs'] } } }));
  assert.throws(() => decide({ suite: 'nope', event: pr() }));
  for (const name of ['frontend', 'rust', 'macos', 'render']) assert.ok(config.suites[name], name);
});

// Drift guard: a file the config calls inert must not be named by code. It catches include_str!("../../../docs/x.md"),
// repo.join("docs/wiki-starter") and the like. Comment-only lines are ignored; anything else (docstrings,
// strings) counts, which errs toward running the suite. Root-level files are checked for ../NAME only, because
// their bare names (README.md) are common fixture names in temp repos. The push run on main stays the backstop.
test('no code names a file that the CI plan treats as inert', () => {
  const root = fileURLToPath(new URL('..', import.meta.url));
  const files = execFileSync('git', ['ls-files', '-z'], { cwd: root, encoding: 'utf8', windowsHide: true })
    .split('\0').filter(Boolean);
  const suites = Object.values(config.suites);
  const inertFiles = files.filter((file) => suites.some((settings) => isInert(file, settings)));
  const needles = new Map();
  for (const file of inertFiles) {
    const parts = file.split('/');
    if (parts.length === 1) {
      needles.set(`../${file}`, file);
      continue;
    }
    for (let depth = 2; depth <= parts.length; depth += 1) needles.set(parts.slice(0, depth).join('/'), file);
  }
  const ownFiles = new Set(['.github/ci-plan.json', 'scripts/ci-plan.mjs', 'scripts/ci-plan.test.mjs']);
  const code = files.filter((file) => /\.(rs|ts|js|mjs|cjs|py|svelte|json|toml|ya?ml|html|css)$/.test(file) &&
    !ownFiles.has(file) && !inertFiles.includes(file) && existsSync(path.join(root, file)));
  const hits = [];
  for (const file of code) {
    const lines = readFileSync(path.join(root, file), 'utf8').split('\n');
    lines.forEach((line, index) => {
      if (/^\s*(\/\/|#|\*|\/\*)/.test(line)) return;
      for (const [needle, target] of needles) {
        if (line.includes(needle)) hits.push(`${file}:${index + 1} names ${needle} (inert: ${target})`);
      }
    });
  }
  assert.deepEqual(hits, [], 'Add these paths to the suites\' "exclude" in .github/ci-plan.json, or stop reading them');
});
