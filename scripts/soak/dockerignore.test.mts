// Tests for the docker-context reduction: the `untracked`-managed
// .dockerignore section. Skips wholesale in a repo with no repo-context
// docker builds (DOCKERIGNORE is null there).
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { test } from 'node:test'

import { DOCKERIGNORE, REPO_ROOT } from './paths.mts'

const skip = DOCKERIGNORE ? false : 'repo has no repo-context docker builds'

const START = '### start auto generated using `untracked`'
const END = '### finished auto generated using `untracked`'

const body = DOCKERIGNORE ? readFileSync(path.join(REPO_ROOT, DOCKERIGNORE), 'utf8') : ''

test('managed .dockerignore carries the untracked markers with content between', { skip }, () => {
  const start = body.indexOf(START)
  const end = body.indexOf(END)
  assert.ok(start !== -1 && end !== -1, 'both markers present')
  assert.ok(end - start > 100, 'generated section is not empty')
})

test('hand-written custom rules survive above the managed section', { skip }, () => {
  const custom = body.slice(0, body.indexOf(START))
  assert.match(custom, /^target\//m, 'build-artifact rule preserved')
  assert.match(custom, /^node_modules\//m, 'node_modules rule preserved')
})

test('the package.json whitelist is honored as trailing negations', { skip }, () => {
  const pkg = JSON.parse(readFileSync(path.join(REPO_ROOT, 'package.json'), 'utf8'))
  const whitelist: string[] = pkg.untracked?.whitelist ?? []
  assert.ok(whitelist.length > 0, 'whitelist declares the load-bearing paths')
  for (const entry of whitelist) {
    // Docker applies patterns anchored to the context root, so only
    // root-level entries need an explicit negation to survive the `.*`
    // dotfile rule; nested ones are untouched by it but must exist.
    if (!entry.includes('/')) {
      assert.ok(body.includes(`!${entry}`), `negation for whitelisted '${entry}'`)
    }
    assert.ok(existsSync(path.join(REPO_ROOT, entry)), `whitelisted path '${entry}' exists`)
  }
})

test('the load-bearing nested .cargo config is not root-anchored away', { skip }, () => {
  // The in-container builders depend on crates/nub-native/.cargo/config.toml;
  // the generated `.*` rule is context-root-anchored so it must NOT appear in
  // a form that matches nested dotdirs.
  assert.ok(!body.includes('**/.*'), 'no recursive dotfile exclusion')
})

// Docker's .dockerignore semantics (moby/patternmatcher): every pattern is
// anchored at the context root, `*` and `?` stay inside one path segment, `**`
// spans segments, a pattern matching a directory drops everything under it,
// and the last matching line wins, so a `!` line re-includes. Checked against
// a real `docker build` context listing: identical for every tracked file.
function globToRegExp(pattern: string): RegExp {
  let re = ''
  for (let i = 0; i < pattern.length; i++) {
    const c = pattern[i]
    if (c === '*' && pattern[i + 1] === '*') {
      i++
      if (pattern[i + 1] === '/') {
        i++
        re += '(?:.*/)?'
      } else {
        re += '.*'
      }
    } else if (c === '*') re += '[^/]*'
    else if (c === '?') re += '[^/]'
    else if (c === '\\') re += `\\${pattern[++i] ?? '\\'}`
    else if (c === '[') {
      const close = pattern.indexOf(']', i + 1)
      re += `[${pattern.slice(i + 1, close).replace(/^!/, '^')}]`
      i = close
    } else re += c.replace(/[.+^${}()|]/g, '\\$&')
  }
  return new RegExp(`^${re}$`)
}

function contextKeeps(dockerignore: string): (file: string) => boolean {
  const rules = dockerignore
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('#'))
    .map((line) => {
      const keep = line.startsWith('!')
      const pattern = path.posix.normalize(keep ? line.slice(1).trim() : line).replace(/^\/+|\/+$/g, '')
      return { keep, re: globToRegExp(pattern) }
    })
  return (file) => {
    const parts = file.split('/')
    const prefixes = parts.map((_, i) => parts.slice(0, i + 1).join('/'))
    let kept = true
    for (const { keep, re } of rules) if (prefixes.some((p) => re.test(p))) kept = keep
    return kept
  }
}

// Paths a Rust build reads outside the including source tree, written as `../`
// string literals: a build script resolves them from its crate root (cargo's
// cwd for it), `include_str!`/`include_bytes!` from the including file. Test,
// bench and example sources are skipped: the context's builds never compile them.
function buildReads(tracked: string[]): Set<string> {
  const reads = new Set<string>()
  for (const file of tracked) {
    if (!file.endsWith('.rs') || /(^|\/)(tests|benches|examples)\//.test(file)) continue
    const src = readFileSync(path.join(REPO_ROOT, file), 'utf8')
    const literals =
      path.posix.basename(file) === 'build.rs'
        ? src.matchAll(/"((?:\.\.\/)+[^"]*)"/g)
        : src.matchAll(/include_(?:str|bytes)!\(\s*"((?:\.\.\/)+[^"]*)"/g)
    for (const [, literal] of literals) {
      const resolved = path.posix.normalize(path.posix.join(path.posix.dirname(file), literal))
      // An ancestor of the reader (`../..` to reach the repo root) names no input.
      if (resolved === '.' || resolved.startsWith('..') || file.startsWith(`${resolved}/`)) continue
      reads.add(resolved)
    }
  }
  return reads
}

test('the context keeps every file a Rust build reads from outside its crate', { skip }, () => {
  const kept = contextKeeps(body)
  // Controls: the filter drops a generic-pattern path and honors a negation.
  assert.equal(kept('tests/conformance/README.md'), false, '`test*` drops tests/')
  assert.equal(kept('tests/docker-smoke/smoke.sh'), true, 'the whitelist re-includes tests/docker-smoke')

  const tracked = execFileSync('git', ['ls-files', '-z'], { cwd: REPO_ROOT, encoding: 'utf8' })
    .split('\0')
    .filter(Boolean)
  const reads = [...buildReads(tracked)]
  assert.ok(reads.length > 0, 'found the build reads (nub-cli/build.rs bakes docs/content/docs)')
  const dropped = tracked.filter(
    (file) => reads.some((read) => file === read || file.startsWith(`${read}/`)) && !kept(file),
  )
  assert.deepEqual(
    dropped,
    [],
    'the Docker build context drops these build inputs: add their directory to ' +
      'package.json `untracked.whitelist`, then run `pnpm run dockerignore:update`',
  )
})
