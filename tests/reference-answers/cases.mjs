// The inputs record.mjs asks npm, pnpm and Node about. Add a case here, re-run
// the recorder, and commit both.

const semver = {
  versions: [
    "0.12.18", "14.21.3", "16.20.2", "18.0.0", "18.17.0", "18.19.0", "20.0.0-rc.1", "20.0.0", "20.6.0",
    "20.11.0", "20.11.1", "20.18.1", "21.0.0", "22.0.0-nightly202401011a2b3c4d5e", "22.0.0", "22.13.0",
    "22.15.0", "23.0.0", "24.0.0", "26.0.0-rc.2", "26.1.0", "27.0.0-pre",
  ],
  // `engines.node`, read with `includePrerelease`.
  engines: [
    ">=20", ">= 20", ">=20.0.0", ">20", ">20.x", ">20.0.0", "<22", "<22.0.0", "<=22", "<=22.0.0", "<27", "<28",
    "^20", "^20.0.0", "^20.11", "^20.11.0", "~20", "~20.11", "~20.11.0", "~> 20.11", "20", "20.x", "20.*", "20.11",
    "20.11.x", "20.11.0", "=20.11.0", "v20.11.0", ">=v20.11", "*", "", "x", ">=18 <21", ">=18.0.0 <=20.11.0",
    "18 || 20 || 22", "^18.19.0 || ^20.11.0 || >=22", "14 || >=16", "18 - 20", "18.17.0 - 20.11.0", "18.x - 20.x",
    ">=20.0.0-rc.1", "^20.0.0-rc.1", "20.0.0-rc.1", ">=22.0.0-nightly", ">=20.0.0-0", "<20.0.0-0", ">=27.0.0-pre",
    "20 ||", "|| 20", "||", "^20 ^20.11", "^18 ^20", ">=0.10.0", "0.12.x", "^0.12", ">=20 <20",
    // No range at all: the check fails.
    "node", "lts/*", "latest", ">=20 and <23", "20.11.0.1", ">=020", "20.11.0beta", ">=20,<23", "!=20",
  ],
  // A version to install, read without it.
  pins: [
    ">=20", "^20", "~20.11", "20.x", "20.11.x", ">=20 <23", "18 || 20 || 22", "18 - 20", ">20.x", "<=22.x", ">20 <23",
    ">=20.0.0-rc.1", "^20.0.0-rc.1", ">=22.0.0-nightly", "^20 ^20.11", ">=20 || lts/*", "20 ||", "~> 20.11", ">=v20.11",
    "= 20.x", "^ 20.11", ">= 20.6 < 24", "20.x || >=26.x", "x.x", "20.*.*", "<18.19 || >=20.6", ">=20 and <23", "!=20",
    ">=20.11.0.1", "| 20",
  ],
  // Compared pairwise.
  ordered: [
    "1.0.0", "1.0.0+build", "v1.0.0", "1.0.0-0", "1.0.0-1", "1.0.0-2", "1.0.0-10", "1.0.0-a", "1.0.0-a.1", "1.0.0-a.1.0",
    "1.0.0-a.b", "1.0.0-A", "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1",
    "1.0.0-rc.1+sha", "1.0.0--", "1.0.0-0a", "1.0.0-9007199254740992", "1.0.0-9007199254740993",
    "1.0.0-99999999999999999999", "0.9.9", "1.0.1", "1.0.1-0", "1.1.0", "2.0.0", "10.0.0",
  ],
};

const members = {
  // Each holds a package.json; `links/b` is a symlink to `packages/b` besides.
  tree: [
    "packages", "packages/a", "packages/b", "packages/ab", "packages/a-temp", "packages/b/nested", "packages/a/examples/x",
    "packages/a/dist", "packages/.hidden", "packages/test", "packages/a/node_modules/z", "node_modules/foo", ".config/x",
    ".github/actions/y", "apps/web", "apps/web/e2e", "apps/api", "apps/group/one", "tools", "plug+in/p", "my dir/p",
    "(group)/p", "../sibling",
  ],
  patterns: [
    ["packages/*"], ["packages/**"], ["**"], ["*"], ["packages"], ["packages/a"], ["packages/*/"], ["./packages/*"],
    ["packages//a"], ["packages/./a"], ["packages/../apps/*"], ["packages\\*"], ["/packages/*"], ["."], ["./"], [""],
    ["packages/**/*"], ["packages/*/**"], ["packages/***"], ["**/packages/*"], ["**/a"], ["**/package"], ["apps/**/one"],
    ["apps/**/web"], ["packages/*/nested"], ["packages/*/examples/*"],
    ["packages/{a,b}"], ["{packages,apps}/*"], ["{packages/a,apps/web}"], ["{packages/a}"], ["packages/{a,b"],
    ["packages/[ab]"], ["packages/[!a]*"], ["packages/[^a]*"], ["packages/[^/]*"], ["packages/[a"], ["packages/?"],
    ["packages/a*"], ["packages/*-*"], ["packages/!(a)"], ["packages/!(a|b)"], ["packages/!(*-temp)"], ["packages/@(a|b)"],
    ["packages/+(a|b)"], ["packages/?(a|b)"], ["packages/*(a|b)"], ["!(packages)/*"], ["(group)/*"], ["plug+in/*"], ["my dir/*"],
    ["packages/*", "!packages/a"], ["!packages/a", "packages/*"], ["packages/*", "!packages/a", "packages/a"],
    ["packages/*", "!./packages/test"], ["packages/*", "!packages/test/"], ["packages/*", "!**/test/**"],
    ["packages/*", "!test"], ["packages/*", "!packages/{a,b}"], ["packages/*", "!packages/!(a)"],
    ["packages/**", "!**/dist"], ["packages/**", "!**/dist/**"], ["packages/**", "!packages/a/**"], ["**", "!apps/**"],
    ["packages/**", "!packages/*"], ["packages/a", "!packages/**", "packages/b"],
    [".config/x"], [".config/*"], [".*/*"], [".github/actions/*"], ["packages/.hidden"], ["packages/.*"],
    ["{.config,packages}/*"], ["packages/{.hidden,a}"], ["packages/*", "packages/.hidden", "!packages/*"],
    ["../sibling"], ["{../sibling,packages/a}"], ["../*"], ["../**"], ["../sibling", "!../*"],
    ["links/*"], ["links/b"], ["links/**"], ["**/b"],
  ],
  // Every text that can hold `packages:` a hand-written reader would trip on.
  yaml: [
    'packages:\n  - "packages/*"\n', "packages:\n- packages/a\n- apps/web\n", "packages : [packages/a]\n",
    '"packages":\n  - packages/a\n', "'packages':\n  - packages/a\n", "packages:\n  -\tpackages/a\n",
    "\ufeffpackages:\n  - packages/a\n", "packages: [packages/a, 'apps/web', \"tools\"]\n", "packages: [packages/a,\n  tools]\n",
    "packages: # which\n  - packages/a # this\n  # not this\n  - tools\n", 'packages:\n  - "packages\\u002fa"\n',
    "packages:\r\n  - packages/a\r\n  - tools\r\n", "---\npackages:\n  - packages/a\n",
    "catalog:\n  packages: 1.0.0\npackages:\n  - packages/a\n", "packages: &p\n  - packages/a\n", "packages:\n  - >-\n    packages/a\n",
    "{ packages: [packages/a] }\n",
  ],
};

const dep = (spec, section = "dependencies", name = "ui") => ({ [section]: { [name]: spec } });
const specCase = (spec, name) => ({
  projects: { app: dep(spec, "dependencies", name), ui: { version: "1.2.3" }, other: { version: "2.0.0" } },
  args: ["--filter", "app..."],
});
const on = (...names) => ({ dependencies: Object.fromEntries(names.map((name) => [name, "workspace:*"])) });

// A project's fields over `name` (its directory) and `version: 1.0.0`; `null` takes one away.
const graph = [
  // Which specs make one project depend on another.
  ...[
    "workspace:*", "workspace:^", "workspace:~", "workspace:^1.0.0", "workspace:^2.0.0", "workspace:ui@*", "workspace:other@*",
    "workspace:other@^1.0.0", "workspace:../ui", "workspace:../other", "link:../ui", "link:../gone", "file:../ui", "file:../other",
    "^1.0.0", "1.2.3", "^2.0.0", "*", "", "latest", "npm:ui@^1.0.0", "npm:ui@^2.0.0", "npm:other@^2.0.0", "npm:left-pad@1.3.0",
    "git+https://example.com/acme/ui.git", "acme/ui", "https://example.com/ui.tgz",
  ].map((spec) => specCase(spec)),
  // pnpm's own default installs the registry's copy for a plain range.
  { ...specCase("^1.0.0"), yaml: "" },
  { ...specCase("workspace:*"), yaml: "" },
  // The section it is declared in.
  ...["devDependencies", "optionalDependencies", "peerDependencies"].map((section) => ({
    projects: { app: dep("workspace:*", section), ui: {} },
    args: ["--filter", "app..."],
  })),
  { projects: { app: dep("workspace:*", "devDependencies"), ui: {} }, args: ["--filter-prod", "app..."] },
  {
    projects: { app: { dependencies: { ui: "workspace:*" }, devDependencies: { ui: "npm:left-pad@1.3.0" } }, ui: {} },
    args: ["--filter", "app..."],
  },
  {
    projects: { app: { dependencies: { ui: "npm:left-pad@1.3.0" }, devDependencies: { ui: "workspace:*" } }, ui: {} },
    args: ["--filter", "app..."],
  },
  // Catalogs, a sibling with no version, two siblings of one name.
  { projects: { app: dep("catalog:"), ui: {} }, yaml: "linkWorkspacePackages: true\ncatalog:\n  ui: ^1.0.0\n", args: ["--filter", "app..."] },
  { projects: { app: dep("catalog:next"), ui: {} }, yaml: "linkWorkspacePackages: true\ncatalogs:\n  next:\n    ui: ^2.0.0\n", args: ["--filter", "app..."] },
  { projects: { app: dep("workspace:^1.0.0"), ui: { version: null } }, args: ["--filter", "app..."] },
  { projects: { app: dep("^1.0.0"), ui: { version: null } }, args: ["--filter", "app..."] },
  {
    projects: { app: dep("workspace:^1.0.0"), "ui-1": { name: "ui", version: "1.1.0" }, "ui-19": { name: "ui", version: "1.9.0" }, "ui-2": { name: "ui", version: "2.0.0" } },
    args: ["--filter", "app..."],
  },
  // Which projects a `...` selector walks to.
  ...[["a..."], ["...c"], ["a^..."], ["...^c"], ["...b..."], ["a...", "!b"]].map((filters) => ({
    projects: { a: on("b"), b: on("c"), c: {}, d: on("c"), e: {} },
    args: filters.flatMap((filter) => ["--filter", filter]),
  })),
  // The order a recursive run takes.
  { projects: { a: on("b", "c"), b: on("d"), c: on("d"), d: {}, e: {} }, args: ["-r"] },
  { projects: { a: dep("workspace:*", "optionalDependencies", "b"), b: dep("workspace:*", "peerDependencies", "c"), c: {} }, args: ["-r"] },
  { projects: { a: dep("npm:left-pad@1.3.0", "dependencies", "b"), b: {} }, args: ["-r"] },
  // `b` is not selected, and `a` still waits for `c`, which it needs through it.
  { projects: { a: on("b"), b: on("c"), c: {} }, args: ["--filter", "a", "--filter", "c"] },
  { projects: { a: on("a", "b"), b: {} }, args: ["-r"] },
  // Cycles: what the cycle needs runs before it, what needs the cycle after.
  { projects: { a: on("b"), b: on("a") }, args: ["-r"] },
  { projects: { a: on("b"), b: on("c"), c: on("b", "d"), d: {} }, args: ["-r"] },
  { projects: { a: on("b"), b: on("c"), c: on("b", "d"), d: {} }, yaml: "ignoreWorkspaceCycles: true\n", args: ["-r"] },
];

const env = [
  "A=1", "A = 1", "  A=1", "A=1  ", "A==1", "A=b=c", "A", "A\nB=1", "=1", "=1\nB=2", "A=", "A=\nB=1", "A= \nB=1", "A=\t\nB=1",
  "A=\n\nB=1", "A= #c\nB=1", "# A=1", "  # A=1\nB=1", "A=1#c", "A=1 # c", "A=#c", "A='1#2' # c", 'A="1#2"', "A=`1#2`",
  "A='1", "A='1\nB=2", 'A="1\nB=2"', "A='1\n2'\nB=3", "A=`1\n2`", 'A="1\\n2"', "A='1\\n2'", "A=1\\n2", 'A="1\\t2"', 'A="a\\"b"',
  "A='1'2\nB=3", "A='1' B=2\nC=3", "A=1'2'", "A=''", 'A=""\nB=1', "A= '1' ", "export A=1", "export  A=1", "export\tA=1", "export A",
  "export A=\nB=1", "export A= \nB=1", "export =1", "exportA=1", "export=1", "A=1\r\nB=2\r\n", "A=1\rB=2", "A='1\r\n2'", "\ufeffA=1",
  "\ufeff# c\nA=1", "A=$B", "A=${B:-c}", "A.B=1", "A-B=1", "1A=1", "A B=1", "\u00e9=1", "A=\u00a01\u00a0", "A: 1", "A=1\nA=2",
  'A={"k":"v"}', "\n\n  \nA=1", "A=1\n   \n  B=2", "A=1\n \t # c\nB=2", "# c\n  # d=1\nA=1", "=", "=\nA=1", "",
];

export { env, graph, members, semver };
