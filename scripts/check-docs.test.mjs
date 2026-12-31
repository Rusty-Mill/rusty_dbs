import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { test } from 'node:test';
import { checkLinks } from './check-docs.mjs';

test('root-relative links resolve against the repository and headings use visible text', () => {
  const pages = {
    'docs/guide.md': '[start](/README.md#install-dbs)\n[again](../README.md#install-dbs-1)',
    'README.md': '## Install [dbs](docs/guide.md) ##\n## Install dbs',
  };
  const result = checkLinks(new Set(Object.keys(pages)), file => pages[file]);
  assert.deepEqual(result, { errors: [], links: 3, documents: 2 });
});

test('bad escapes and missing files do not mask subsequent errors', () => {
  const result = checkLinks(new Set(['deleted.md', 'guide.md']), file => {
    if (file === 'deleted.md') throw Object.assign(new Error(), { code: 'ENOENT' });
    return '[file](bad%ZZ)\n[anchor](#%)\n[missing](gone.md)\n[heading](#gone)';
  });
  assert.deepEqual(result.errors, [
    'deleted.md: cannot read tracked file (ENOENT)',
    'guide.md:1 malformed URL escape bad%ZZ',
    'guide.md:2 malformed URL escape #%',
    'guide.md:3 missing target gone.md',
    'guide.md:4 missing heading #gone',
  ]);
});

test('Git excludes migration databases without hiding unrelated backups', () => {
  const snapshots = [
    'dbs.sqlite3.pre-migrate-v1-100.bak',
    'crates/dbs-cli/dbs.sqlite3.pre-migrate-v0-0.bak',
    'custom/storage.db.pre-migrate-v12-1700000000000.bak',
  ];
  const output = execFileSync('git', [
    'check-ignore', '--no-index', '-v', '--', ...snapshots, 'notes.bak',
  ], { encoding: 'utf8' });
  const matched = output.trim().split(/\r?\n/).filter(line => line.startsWith('.gitignore:'));
  assert.deepEqual(matched.map(line => line.split('\t')[1]), snapshots);
});
