#!/usr/bin/env node
// Downloads the names of the 100,000 npm packages with the most downloads, the
// most downloaded first, as a JSON array:
//
//   node scripts/generate-popular-names.mjs <out.json>
//
// crates/aube-resolver/build.rs embeds the list. The release workflow runs this
// once and gives every platform's build the same file.
import { createHash } from 'node:crypto'
import { mkdir, writeFile } from 'node:fs/promises'
import { dirname } from 'node:path'

// Pinned, because the similar-name check on `add` lets every listed name pass.
// To move the pin, set COMMIT to a newer commit, run this, look for lookalikes
// among the new names, and set SHA256 to the checksum it reports.
const COMMIT = '61920c96bb13b3e60a0b478fec61a0bb8e047155' // 2026-12-21
const SHA256 = 'e67fe50bede51b29b6fb939fa555eaaa71254aae802eba6c190a2d2a5d86086d'
const SOURCE = `https://raw.githubusercontent.com/jdx/aube-primer-packages/${COMMIT}/data/popular.json`
const ATTEMPTS = 5

const [out] = process.argv.slice(2)
if (!out) throw new Error('usage: generate-popular-names.mjs <out.json>')

let names
for (let attempt = 1; names === undefined; attempt++) {
  try {
    const res = await fetch(SOURCE, { signal: AbortSignal.timeout(60_000) })
    if (!res.ok) throw new Error(`HTTP ${res.status}`)
    names = Buffer.from(await res.arrayBuffer())
  } catch (err) {
    const reason = err.cause?.code ?? err.message
    if (attempt === ATTEMPTS) throw new Error(`${SOURCE}: ${reason}`)
    console.error(`${reason}, trying again (${attempt} of ${ATTEMPTS - 1})`)
    await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** (attempt - 1)))
  }
}

const sha256 = createHash('sha256').update(names).digest('hex')
if (sha256 !== SHA256) throw new Error(`${SOURCE} has the checksum ${sha256}, expected ${SHA256}`)

await mkdir(dirname(out), { recursive: true })
await writeFile(out, names)
