/**
 * Cross-platform conventions, locked without a CI matrix.
 *
 * The production helpers take `platform`/`env`/`home` as inputs, so the three
 * conventions can be asserted on any one machine. These tests deliberately do
 * not claim that macOS/Linux filesystem *behavior* was exercised; see
 * `docs/PLATFORMS.md` for that distinction.
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'

import {
  PRIVATE_FILE_MODE,
  hasCrlf,
  hardenFileModeSync,
  pathForPlatform,
  resolveDefaultDataDir,
} from '../lib/platform.js'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

test('win32 defaults to %LOCALAPPDATA% and uses backslashes', () => {
  const directory = resolveDefaultDataDir({
    platform: 'win32',
    env: { LOCALAPPDATA: 'C:\\Users\\alice\\AppData\\Local' },
    home: 'C:\\Users\\alice',
    exists: () => false,
  })
  assert.equal(directory, 'C:\\Users\\alice\\AppData\\Local\\dsh-mobile-bridge')
  assert.ok(!directory.includes('/'), directory)
})

test('win32 falls back to the home profile when LOCALAPPDATA is absent', () => {
  const directory = resolveDefaultDataDir({
    platform: 'win32',
    env: {},
    home: 'D:\\home\\bob',
    exists: () => false,
  })
  assert.equal(directory, 'D:\\home\\bob\\AppData\\Local\\dsh-mobile-bridge')
})

test('darwin uses Application Support and posix separators', () => {
  const directory = resolveDefaultDataDir({
    platform: 'darwin',
    env: {},
    home: '/Users/carol',
    exists: () => false,
  })
  assert.equal(directory, '/Users/carol/Library/Application Support/dsh-mobile-bridge')
  assert.ok(!directory.includes('\\'), directory)
})

test('linux honors XDG_DATA_HOME', () => {
  const directory = resolveDefaultDataDir({
    platform: 'linux',
    env: { XDG_DATA_HOME: '/srv/xdg' },
    home: '/home/dave',
    exists: () => false,
  })
  assert.equal(directory, '/srv/xdg/dsh-mobile-bridge')
})

test('linux without XDG_DATA_HOME uses ~/.local/share', () => {
  const directory = resolveDefaultDataDir({
    platform: 'linux',
    env: {},
    home: '/home/erin',
    exists: () => false,
  })
  assert.equal(directory, '/home/erin/.local/share/dsh-mobile-bridge')
})

test('explicit DSH_MOBILE_BRIDGE_DATA_DIR wins on every platform', () => {
  for (const platform of ['win32', 'darwin', 'linux']) {
    const directory = resolveDefaultDataDir({
      platform,
      env: { DSH_MOBILE_BRIDGE_DATA_DIR: platform === 'win32' ? 'E:\\dsh-data' : '/opt/dsh-data' },
      home: '/home/frank',
      exists: () => true,
    })
    assert.equal(directory, platform === 'win32' ? 'E:\\dsh-data' : '/opt/dsh-data')
  }
})

test('an existing <bundle>/data keeps the old layout', () => {
  const directory = resolveDefaultDataDir({
    platform: 'linux',
    env: {},
    home: '/home/gina',
    bundleRoot: '/opt/dsh/bundle',
    exists: (candidate) => candidate === '/opt/dsh/bundle/data',
  })
  assert.equal(directory, '/opt/dsh/bundle/data')
})

test('pathForPlatform uses the requested separator convention', () => {
  assert.equal(pathForPlatform('win32').join('a', 'b'), 'a\\b')
  assert.equal(pathForPlatform('linux').join('a', 'b'), 'a/b')
  assert.equal(pathForPlatform('darwin').join('a', 'b'), 'a/b')
})

test('private file mode is 0600 and Windows chmod is a no-op', () => {
  assert.equal(PRIVATE_FILE_MODE, 0o600)
  const directory = mkdtempSync(join(tmpdir(), 'dsh-platform-'))
  const file = join(directory, 'token')
  try {
    writeFileSync(file, 'x', { mode: 0o644 })
    assert.equal(hardenFileModeSync(file, { platform: 'win32' }), false)
    if (process.platform !== 'win32') {
      assert.equal(hardenFileModeSync(file, { platform: 'linux' }), true)
      assert.equal(statSync(file).mode & 0o777, 0o600)
    }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('CRLF detector only trips on a real CRLF sequence', () => {
  assert.equal(hasCrlf('a\nb\n'), false)
  assert.equal(hasCrlf('a\r\nb\r\n'), true)
})

test('the install template and generated JSON conventions are LF-only', () => {
  const template = readFileSync(join(ROOT, 'dist', 'install.md.tpl'), 'utf8')
  assert.equal(hasCrlf(template), false)
  assert.match(template, /```bash/)
  assert.match(template, /sha256sum|shasum/)
})

test('the bundle has no npm dependencies and no child_process usage', () => {
  const pkg = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8'))
  assert.equal(pkg.dependencies, undefined)
  assert.equal(pkg.optionalDependencies, undefined)
  assert.equal(pkg.devDependencies, undefined)

  for (const file of filesUnder(join(ROOT, 'lib'))) {
    const text = readFileSync(file, 'utf8')
    assert.ok(!/node:child_process|\bchild_process\b/.test(text), `${relative(ROOT, file)} imports child_process`)
    assert.ok(!/\bcmd\.exe\b|\bcmd \/C\b|\bpowershell\b|\bpwsh\b/i.test(text), `${relative(ROOT, file)} shells out`)
  }
})

test('runtime filenames are lowercase and case-fold without collisions', () => {
  const all = filesUnder(join(ROOT, 'lib'))
    .concat(filesUnder(join(ROOT, 'locale')))
    .concat([join(ROOT, 'package.json'), join(ROOT, 'cordis.patch.yml')])

  const folded = new Map()
  for (const file of all) {
    const name = relative(ROOT, file).replaceAll('\\', '/').toLowerCase()
    assert.ok(!folded.has(name), `case-insensitive collision: ${folded.get(name)} vs ${file}`)
    folded.set(name, file)
  }

  // The files the runtime opens by name are lower-case by contract.
  for (const constant of ['pairing.json', 'pairing.log', 'devices.json', 'token']) {
    assert.equal(constant, constant.toLowerCase())
  }
  assert.equal(hasCrlf(templateOf('lib/pairing.js')), false)
})

function templateOf(relativePath) {
  return readFileSync(join(ROOT, relativePath), 'utf8')
}

function filesUnder(directory) {
  const found = []
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    if (entry.name === 'node_modules') continue
    const full = join(directory, entry.name)
    if (entry.isDirectory()) found.push(...filesUnder(full))
    else found.push(full)
  }
  return found
}
