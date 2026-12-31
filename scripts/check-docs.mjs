// Run from the workspace root. Only tracked files can be linked on GitHub.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join, posix } from 'node:path';

const read = file => readFileSync(file, 'utf8');
const run = (cmd, args) => execFileSync(cmd, args, { encoding: 'utf8', input: '', timeout: 15000 });
const errors = [];
const inventory = 'docs/reference/connectors.md';

function checkLinks() {
  const files = new Set(run('git', ['ls-files', '-z']).split('\0').filter(Boolean));
  const anchors = new Map();
  const links = [];
  for (const file of files) {
    if (!file.endsWith('.md')) continue;
    const ids = new Set();
    anchors.set(file, ids);
    let fence;
    for (const [index, line] of read(file).split(/\r?\n/).entries()) {
      if (fence) {
        if (line.trim().startsWith(fence)) fence = undefined;
        continue;
      }
      fence = line.match(/^ {0,3}(`{3,}|~{3,})/)?.[1];
      if (fence) continue;

      // GitHub-style ATX heading IDs, including repeated section names.
      const heading = line.match(/^ {0,3}#{1,6}\s+(.+)/);
      if (heading) {
        const slug = heading[1].trim().toLowerCase()
          .replace(/[^\p{L}\p{M}\p{N}_ -]/gu, '').replaceAll(' ', '-');
        let id = slug;
        for (let n = 1; ids.has(id); n++) id = slug + '-' + n;
        ids.add(id);
      }
      const prose = line.replace(/(`+).+?\1/g, '');
      for (const m of prose.matchAll(/<(?:a|span)\b[^>]*\b(?:id|name)=["']([^"']+)["']/gi)) ids.add(m[1]);
      // Inline links/images, reference definitions and embedded HTML.
      const destinations = /\]\(\s*<?([^\s)>]+)|^ {0,3}\[[^\]]+\]:\s*<?([^\s>]+)|\b(?:href|src)=["']([^"']+)["']/gi;
      for (const m of prose.matchAll(destinations)) {
        const url = m[1] || m[2] || m[3];
        if (!/^(?:[a-z][\w+.-]*:|\/\/)/i.test(url)) links.push({ file, line: index + 1, url });
      }
    }
  }

  for (const { file, line, url } of links) {
    const [pathname, fragment] = url.split('#');
    const relative = decodeURIComponent(pathname.split('?')[0]);
    const target = relative ? posix.join(posix.dirname(file), relative).replace(/\/$/, '') : file;
    const dir = [...files].some(name => name.startsWith(target + '/'));
    if (!files.has(target) && !dir && target !== '.') {
      errors.push(file + ':' + line + ' missing target ' + url);
    } else if (fragment && anchors.has(target) && !anchors.get(target).has(decodeURIComponent(fragment))) {
      errors.push(file + ':' + line + ' missing heading ' + url);
    }
  }
  console.log('Checked %d local links in %d Markdown files', links.length, anchors.size);
}

function checkInventory() {
  const cargo = JSON.parse(run('cargo', ['metadata', '--locked', '--offline', '--no-deps', '--format-version', '1']));
  const expected = new Map();
  for (const pkg of cargo.packages) {
    for (const { name, kind } of pkg.targets) {
      if (!kind.includes('bin') || !name.startsWith('dbs-connector-')) continue;
      const binary = join(cargo.target_directory, 'debug', name + (process.platform === 'win32' ? '.exe' : ''));
      // EOF after the handshake. No credentials or fetch context are sent.
      const { type } = JSON.parse(run(binary, []));
      const build = cargo.workspace_default_members.includes(pkg.id) ? 'Default' : 'Extra';
      if (!type || expected.has(name)) errors.push('Invalid or duplicate connector: ' + name);
      expected.set(name, { type, build });
    }
  }
  const count = expected.size;
  const types = new Set();
  for (const [index, line] of read(inventory).split(/\r?\n/).entries()) {
    if (!line.startsWith('|') || /^\|\s*(Config type|---)/.test(line)) continue;
    const [, type, name, build] = line.split('|').map(cell => cell.trim().replaceAll('`', ''));
    const where = inventory + ':' + (index + 1) + ' ';
    const actual = expected.get(name);
    if (types.has(type)) errors.push(where + 'duplicate type ' + type);
    types.add(type);
    if (!actual) errors.push(where + 'unknown or repeated binary ' + name);
    else if (actual.type !== type || actual.build !== build) {
      errors.push(where + name + ' should be ' + actual.type + ' / ' + actual.build);
    }
    expected.delete(name);
  }
  for (const name of expected.keys()) errors.push(inventory + ': missing ' + name);
  const advertised = read('README.md').match(/\[(\d+) source connectors\]/)?.[1];
  if (!count || Number(advertised) !== count) errors.push('README.md: expected ' + count + ' source connectors');
  console.log('Checked %d connector handshakes', count);
}

if (process.argv[2] === 'links') checkLinks();
else if (process.argv[2] === 'inventory') checkInventory();
else throw new Error('Usage: node scripts/check-docs.mjs links|inventory');
if (errors.length) {
  console.error(errors.join('\n'));
  process.exitCode = 1;
}
