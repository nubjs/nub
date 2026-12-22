// The newest release is read from the address github.com/nubjs/nub/releases/latest
// redirects to, never from GitHub's API. The API refuses an address after 60 anonymous
// calls in an hour, and an office, a CI provider or a Docker host is one address, so an
// install without a version failed there with a 403.
//
// Run: node --test scripts/release-lookup.test.mts
import assert from 'node:assert/strict'
import { readdirSync, readFileSync, statSync } from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const ROOT = fileURLToPath(new URL('..', import.meta.url))
// What reaches a user's machine. vendor/aube is left out: its one lookup is aube's own
// version switch, which only aube's command line runs.
const SHIPPED = ['install.sh', 'install.ps1', 'site/public', 'setup-node', 'install', 'npm-ci', 'npm', 'runtime', 'crates']
const API_LOOKUP = /api\.github\.com\/repos\/[^\s"'`]*\/releases/

const sources = (entry: string): string[] => {
  if (!statSync(path.join(ROOT, entry)).isDirectory()) {
    return /\.(sh|ps1|yml|rs|[cm]?[jt]s|json|rb)$/.test(entry) ? [entry] : []
  }
  if (/^(node_modules|target)$/.test(path.basename(entry))) return []
  return readdirSync(path.join(ROOT, entry)).flatMap((name) => sources(`${entry}/${name}`))
}

void test('nothing that ships asks the GitHub API for a release', () => {
  assert.match('https://api.github.com/repos/{RELEASE_REPO}/releases/latest', API_LOOKUP)
  const files = SHIPPED.flatMap(sources)
  for (const file of ['install.sh', 'install.ps1', 'site/public/install.sh', 'setup-node/action.yml', 'crates/nub-cli/src/cli.rs']) {
    assert.ok(files.includes(file), `${file} was not scanned`)
  }
  const callers = files.filter((file) => API_LOOKUP.test(readFileSync(path.join(ROOT, file), 'utf8')))
  assert.deepEqual(callers, [], 'these files look a release up through the API; follow the redirect of /releases/latest')
})
