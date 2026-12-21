// Which versions of a package the primer holds. The resolver trusts a seed's
// versions only under the contract below, so every way of choosing them lives
// here, where scripts/primer-select.test.mts checks it.

// The newest `keepVersions` by publish time, minus anything older than
// `pruneAgeDays` that is neither the highest of its `major.minor` line nor a
// dist-tag target. A fresh resolve takes the newest version a range admits, so
// an old version only wins when its whole line is old — and both `^x` and
// `~x.y` land on the highest of a line, which stays. Every other shape can
// land on a dropped version (`<4.17.21` against lodash: 4.17.20 is dropped,
// 4.16.6 stays), so a pruned seed is flagged `sparse` and the resolver
// refetches such picks (`semver_util::sparse_pick_needs_refetch`). That
// contract is what the highest-of-line rule exists for: the resolver needs
// the highest version of every line, held here, or listed as `selectChosen`
// lists it. The per-version SHA-512 is the primer's dominant byte cost and
// does not compress, so every pruned version is ~100 bytes off the shipped
// binary.
export function selectVersions(packument, keepVersions, pruneAgeDays) {
  const time = packument.time ?? {}
  const versions = Object.keys(packument.versions ?? {})
  const byTime = versions.filter((v) => time[v]).sort((a, b) => time[a].localeCompare(time[b]))
  const ordered = byTime.length ? byTime : versions
  const kept = keepVersions === Infinity ? ordered : ordered.slice(-keepVersions)
  if (pruneAgeDays === Infinity || !byTime.length) return { selected: kept, sparse: false }
  const cutoff = Date.now() - pruneAgeDays * 86_400_000
  const pinned = new Set([...highestOfLines(versions), ...Object.values(packument['dist-tags'] ?? {})])
  const selected = kept.filter((v) => pinned.has(v) || Date.parse(time[v]) >= cutoff)
  return { selected, sparse: selected.length < kept.length }
}

// A `--selection` seed holds exactly the chosen versions and the dist-tag
// targets. The resolver reads each line's highest from what a seed holds plus
// `droppedTops`, the highest of each line the seed leaves out, so a line
// skipped whole, or held without its top, still shows the version above a
// pick and the pick is refetched. A listed version costs a string, where a
// held one costs its metadata. Lines below the lowest held version are not
// listed: nothing in them can outrank a pick from the seed.
export function selectChosen(packument, chosen) {
  const time = packument.time ?? {}
  const versions = Object.keys(packument.versions ?? {})
  const keep = new Set(versions.filter((v) => chosen.has(v)))
  if (!keep.size) return { selected: [], sparse: false, droppedTops: [] }
  for (const v of Object.values(packument['dist-tags'] ?? {})) if (packument.versions[v]) keep.add(v)
  const floor = [...keep].reduce((low, v) => (compareVersions(v, low) < 0 ? v : low))
  const droppedTops = [...highestOfLines(versions)]
    .filter((v) => !keep.has(v) && compareVersions(v, floor) >= 0)
    .sort(compareVersions)
  const byTime = (v) => time[v] ?? '\uffff'
  const selected = versions.filter((v) => keep.has(v)).sort((a, b) => byTime(a).localeCompare(byTime(b)))
  return { selected, sparse: selected.length < versions.length, droppedTops }
}

export function highestOfLines(versions) {
  const highest = new Map()
  for (const v of versions) {
    const line = versionLine(v)
    const cur = highest.get(line)
    if (cur === undefined || compareVersions(v, cur) > 0) highest.set(line, v)
  }
  return highest.values()
}

// `major.minor`, with prereleases on their own line so a newer `-beta` never
// evicts the stable release a caret range actually resolves to.
export function versionLine(version) {
  const m = /^(\d+)\.(\d+)\.\d+(-)?/.exec(version)
  return m ? `${m[1]}.${m[2]}${m[3] ? '-pre' : ''}` : version
}

// Semver precedence: numeric core, then prerelease identifiers (numeric
// before alphanumeric, a shorter prefix first).
export function compareVersions(a, b) {
  const pa = parseVersion(a)
  const pb = parseVersion(b)
  if (pa === null || pb === null) return a.localeCompare(b)
  for (let i = 0; i < 3; i++) if (pa.core[i] !== pb.core[i]) return pa.core[i] - pb.core[i]
  if (!pa.pre.length || !pb.pre.length) return pb.pre.length - pa.pre.length
  const n = Math.max(pa.pre.length, pb.pre.length)
  for (let i = 0; i < n; i++) {
    const x = pa.pre[i]
    const y = pb.pre[i]
    if (x === undefined) return -1
    if (y === undefined) return 1
    const nx = /^\d+$/.test(x)
    const ny = /^\d+$/.test(y)
    if (nx && ny) {
      if (Number(x) !== Number(y)) return Number(x) - Number(y)
    } else if (nx !== ny) {
      return nx ? -1 : 1
    } else if (x !== y) {
      return x < y ? -1 : 1
    }
  }
  return 0
}

export function parseVersion(version) {
  const m = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(version)
  if (!m) return null
  return { core: [Number(m[1]), Number(m[2]), Number(m[3])], pre: m[4] ? m[4].split('.') : [] }
}
