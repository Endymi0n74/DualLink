// Vérifie que la version est identique dans les six fichiers de métadonnées et
// les deux badges README. Ne réécrit rien: signale les écarts et sort en
// erreur, pour bloquer une release incohérente.

import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');

function read(path) {
  return readFileSync(resolve(ROOT, path), 'utf8');
}

function jsonVersion(text) {
  return JSON.parse(text).version;
}

// `[package]` de Cargo.toml: la première clé `version` de la section.
function tomlVersion(text, section) {
  let current = '';

  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();

    if (trimmed.startsWith('[')) {
      current = trimmed;
      continue;
    }

    if (current !== `[${section}]`) {
      continue;
    }

    const match = trimmed.match(/^version\s*=\s*"([^"]+)"/);
    if (match) {
      return match[1];
    }
  }

  return null;
}

// Cargo.lock: bloc `[[package]]` dont le nom est `name`.
function lockVersion(text, name) {
  const blocks = text.replace(/\r\n/g, '\n').split('\n\n');
  const block = blocks.find((candidate) => candidate.split('\n').includes(`name = "${name}"`));

  return block ? block.match(/^version = "([^"]+)"$/m)?.[1] ?? null : null;
}

function manifestVersion(text) {
  return text.match(/<assemblyIdentity[\s\S]*?version="([^"]+)"/)?.[1] ?? null;
}

function badgeVersion(text) {
  return text.match(/badge\/Version-([0-9.]+)-brightgreen/)?.[1] ?? null;
}

const checks = [
  ['package.json', 'package.json', jsonVersion],
  ['package-lock.json', 'package-lock.json (racine)', jsonVersion],
  ['package-lock.json', 'package-lock.json (packages)', (text) => JSON.parse(text).packages?.['']?.version ?? null],
  ['src-tauri/Cargo.toml', 'src-tauri/Cargo.toml', (text) => tomlVersion(text, 'package')],
  ['src-tauri/Cargo.lock', 'src-tauri/Cargo.lock', (text) => lockVersion(text, 'duallink')],
  ['src-tauri/tauri.conf.json', 'src-tauri/tauri.conf.json', jsonVersion],
  ['src-tauri/app.manifest', 'src-tauri/app.manifest', manifestVersion],
  ['README.md', 'README.md', badgeVersion],
  ['README.en.md', 'README.en.md', badgeVersion],
];

const expected = jsonVersion(read('package.json'));
if (!expected) {
  console.error('package.json ne porte aucune version.');
  process.exit(1);
}

let failures = 0;

console.log(`Version attendue (package.json): ${expected}`);

for (const [path, label, extract] of checks) {
  let actual;

  try {
    actual = extract(read(path));
  } catch (error) {
    actual = `illisible (${error.message})`;
  }

  // app.manifest porte quatre nombres: 1.3.6 devient 1.3.6.0.
  const matches = actual === expected
    || (label === 'src-tauri/app.manifest' && actual === `${expected}.0`);

  if (!matches) {
    failures += 1;
  }

  console.log(`${matches ? 'OK   ' : 'ÉCART'} ${label}: ${actual ?? 'absent'}${matches ? '' : ` (attendu ${expected})`}`);
}

if (failures > 0) {
  console.error(`${failures} écart(s) de version.`);
  process.exit(1);
}
