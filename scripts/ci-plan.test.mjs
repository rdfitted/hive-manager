import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { globToRegExp, plan, validateConfig } from './ci-plan.mjs';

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
