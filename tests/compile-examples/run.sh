# Runs the documented examples of `nub compile` and prints what each one prints.
# A line "OK <name>" or "BAD <name>" per example; transcripts between "@@@ <name>" and "@@@ end".
set -uo pipefail
. tests/lib/host-guard.sh; require_disposable_host "npm packages and compiled programs"
export NUB_ALLOW_INCOMPLETE_RUNTIME=1 CARGO_TERM_COLOR=never NO_COLOR=1; T0=$SECONDS; m() { echo "=== [$((SECONDS-T0))s] $*"; }
mkdir -p runtime/addons; [ -f runtime/addons/nub-native.node ] || printf placeholder > runtime/addons/nub-native.node
B=$HOME/b; mkdir -p "$B/bin"; T=${CARGO_TARGET_DIR:-target}; V=26.15.1; P=$(mktemp -d)
if [ "$(uname)" = Darwin ]; then N=darwin-arm64; sha256sum() { shasum -a 256 "$@"; }; else N=linux-x64; fi
[ $N = linux-x64 ] && (sudo apt-get update -qq; sudo DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=120 install -y -qq libatomic1 docker.io) > /tmp/apt.log 2>&1 & APT=$!
(cd "$P" && curl -sSfL https://nodejs.org/dist/v$V/node-v$V-$N.tar.gz | tar -xz) & DL=$!
(cd crates/nub-launcher && cargo build --release 2>&1 | grep -E "^error|Finished")
# A release carries these packages, and a program for an older Node needs them. The workflow has staged them.
[ -d runtime/node_modules ] || { npm ci --ignore-scripts > /tmp/ci.log 2>&1; mkdir -p runtime/node_modules/@{js-temporal,oxc-project,petamoriken}; for p in @js-temporal/polyfill @oxc-project/runtime @petamoriken/float16 jsbi urlpattern-polyfill; do cp -R "node_modules/$p" "runtime/node_modules/$p"; done; }
# As a release is built, but for the linking of all crates into one, since the transcripts show times.
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release -p nub-cli --features embed-runtime,compile --bin nub > /tmp/b.log 2>&1; rc=$?; m "build rc $rc"; [ $rc = 0 ] || { tail -40 /tmp/b.log; exit 1; }
cp "$T/release/nub" "$B/bin/nub"; cp "$(ls -t "$T/release/nub-launcher" crates/nub-launcher/target/release/nub-launcher 2>/dev/null | head -1)" "$B/launcher"
wait $DL; [ $N = linux-x64 ] && { wait $APT; m "apt rc $?"; }
# Strips the Node of another platform.
[ $N = linux-x64 ] || ln -s "$(ls /opt/homebrew/opt/llvm*/bin/llvm-strip | tail -1)" "$B/bin/llvm-strip"; [ -z "${LINUX_LAUNCHER:-}" ] || chmod +x "$LINUX_LAUNCHER"
W=$(cd "$(mktemp -d)" && pwd -P); sandbox_user_env "$W"; export PATH=$B/bin:$P/node-v$V-$N/bin:$PATH __NUB_LAUNCHER_TEMPLATE=$B/launcher
A=$W/app; mkdir -p "$A"; cd "$A"; E=$W/empty; mkdir -p "$E"; NONODE=/usr/bin:/bin
ok() { local n=$1 want=$2 got=$3; if [ "$got" = "$want" ]; then echo "OK $n"; else echo "BAD $n: wanted [$want] got [$(printf %s "$got" | head -c 900)]"; fi; }
cap() { local n=$1; shift; echo "@@@ $n"; echo "\$ $*"; "$@" 2>&1 | sed "s#$A/##g"; echo "@@@ end"; }
size() { echo "SIZE $1 $(($(wc -c < "$2"))) bytes, gzip $(($(gzip -9c "$2" | wc -c)))"; }
away() { (cd "$E" && env -i HOME="$W/h$RANDOM" PATH=$NONODE "$@" 2>&1); }
echo '{"name":"demo","version":"1.2.3","type":"module"}' > package.json; echo $V > .node-version
npm i --no-fund --no-audit commander better-sqlite3 sharp picocolors > /tmp/npm.log 2>&1; m "npm rc $?"

cat > app.ts <<'X'
import { Command } from "commander";
enum Mood { Plain = "Hello" }
const program = new Command("app").version("1.2.3").argument("[name]", "who to greet", "world");
program.action((name: string) => console.log(`${Mood.Plain}, ${name}!`));
program.parse();
X
nub compile app.ts > /dev/null 2>&1; cap plain nub compile app.ts; ok plain-runs "Hello, Ada!" "$(away "$A/app" Ada)"; nub compile app.ts --target 24 --out app-24 > /dev/null 2>&1; ok one-file-runs "Hello, Ada!" "$(away "$A/app-24" Ada)"; size plain app-24; sha256sum app > /tmp/1; nub compile app.ts > /dev/null 2>&1; sha256sum -c /tmp/1 > /dev/null 2>&1 && echo "OK same-bytes" || echo "BAD same-bytes"
nub compile app.ts --smol --out app-smol > /dev/null 2>&1; size smol app-smol; ok smol-runs "Hello, Ada!" "$(cd "$E" && "$A/app-smol" Ada 2>&1)"
mv .node-version /tmp/nv; cap no-pin nub compile app.ts; mv /tmp/nv .node-version
(export __NUB_LAUNCHER_TEMPLATE=${LINUX_LAUNCHER:-$B/launcher}; nub compile app.ts --platform linux-x64 --platform win32-x64 > /dev/null 2>&1; cap platforms nub compile app.ts --platform darwin-arm64 --platform linux-x64 --platform win32-x64; cap two-platforms nub compile app.ts --platform linux-x64 --platform win32-x64); ls -l app-* | awk '{print "FILE", $5, $9}'

mkdir -p src; echo 'create table t (a);' > src/schema.sql; echo '<h1>hi</h1>' > src/page.html; echo 'KEY=1' > src/.env
cat > src/main.ts <<'X'
import { readFileSync } from "node:fs";
import { join } from "node:path";
const schema = readFileSync(join(import.meta.dirname, "schema.sql"), "utf8");
const page = readFileSync(new URL("./page.html", import.meta.url));
console.log(schema.trim(), String(page).trim());
X
nub compile src/main.ts > /dev/null 2>&1; cap files nub compile src/main.ts; ok files-run "create table t (a); <h1>hi</h1>" "$(away "$A/main")"; size unpacks main
cat > src/secret.ts <<'X'
import { readFileSync } from "node:fs";
import { join } from "node:path";
console.log(readFileSync(join(import.meta.dirname, ".env"), "utf8").trim());
X
cap secret nub compile src/secret.ts
mkdir -p public locales; echo css > public/a.css; echo map > public/a.map; echo '{"hi":"moin"}' > locales/de.json
cat > inc.ts <<'X'
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
const l = process.argv[2];
console.log(readdirSync(join(import.meta.dirname, "public")).join(), readFileSync(join(import.meta.dirname, "locales", `${l}.json`), "utf8").trim());
X
cap include nub compile inc.ts --include public --include "locales/*.json" --exclude "public/**/*.map"; ok include-runs 'a.css {"hi":"moin"}' "$(away "$A/inc" de)"
cat > beside.ts <<'X'
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
const dir = dirname(process.execPath);
console.log(readFileSync(join(dir, "config.json"), "utf8").trim());
X
nub compile beside.ts --out "$E/beside" > /tmp/o 2>&1 || cat /tmp/o; echo '{"port":1}' > "$E/config.json"; ok beside '{"port":1}' "$(away "$E/beside")"
echo 'Be brief.' > prompt.md; echo 'port: 80' > config.yaml; cp "$(find node_modules -name '*.png' | head -1)" logo.png 2>/dev/null || printf 'png' > logo.png; echo '<p>x</p>' > t.html
cat > imp.ts <<'X'
import { existsSync } from "node:fs";
import prompt from "./prompt.md";
import config from "./config.yaml";
import logo from "./logo.png";
import html from "./t.html";
console.log(prompt.trim(), config.port, existsSync(logo), html.trim());
X
nub compile imp.ts --loader .html=text > /tmp/o 2>&1 || cat /tmp/o; ok imports "Be brief. 80 true <p>x</p>" "$(away "$A/imp")"

cat > db.ts <<'X'
import Database from "better-sqlite3";
const db = new Database(":memory:");
console.log(db.prepare("select 40 + 2 as n").get());
X
cap addon nub compile db.ts; ok addon-runs "{ n: 42 }" "$(away "$A/db")"
cat > img.ts <<'X'
import sharp from "sharp";
const { width } = await sharp({ create: { width: 8, height: 8, channels: 3, background: "red" } }).png().toBuffer({ resolveWithObject: true }).then((r) => r.info);
console.log(width);
X
nub compile img.ts > /tmp/o 2>&1 || cat /tmp/o; ok sharp-runs 8 "$(away "$A/img")"; cap addon-cross nub compile img.ts --platform win32-x64
X2=$W/cross; mkdir -p "$X2"; echo '{"name":"cross","version":"1.0.0","type":"module","dependencies":{"sharp":"*"}}' > "$X2/package.json"; cp img.ts .node-version "$X2/"
(cd "$X2" && nub install --os current,win32 --cpu current,x64 > /tmp/x 2>&1 && env -u __NUB_LAUNCHER_TEMPLATE nub compile img.ts --platform win32-x64 >> /tmp/x 2>&1); ok cross-install "yes" "$([ -s "$X2/img.exe" ] && echo yes || tail -20 /tmp/x)"
cat > ext.ts <<'X'
import pc from "picocolors";
console.log(typeof pc.red);
X
nub compile ext.ts --external picocolors --out "$E/ext" > /tmp/o 2>&1 || cat /tmp/o; mkdir -p "$W/has/node_modules"; cp -r node_modules/picocolors "$W/has/node_modules/"; ok external function "$(cd "$W/has" && "$E/ext" 2>&1)"
mkdir -p "$W/has/plugins"; echo 'export default "plugin ran"' > "$W/has/plugins/a.mjs"
cat > plug.ts <<'X'
const name = process.argv[2];
const plugin = await import(name);
console.log(plugin.default);
X
cap dynamic nub compile plug.ts; nub compile plug.ts --allow-dynamic-import > /tmp/o 2>&1 || cat /tmp/o; ok dynamic-runs "plugin ran" "$(cd "$W/has" && "$A/plug" ./plugins/a.mjs 2>&1)"
mkdir -p commands; echo 'export default "hello ran"' > commands/hello.ts; echo 'export const load = async (name: string) => (await import(name)).default;' > src/plugins.ts
cat > both.ts <<'X'
import { load } from "./src/plugins.ts";
const [name, plugin] = process.argv.slice(2);
const command = await import(`./commands/${name}.ts`);
console.log(command.default, await load(plugin));
X
nub compile both.ts --allow-dynamic-import src/plugins.ts > /tmp/o 2>&1 || cat /tmp/o; ok dynamic-both "hello ran plugin ran" "$(cd "$W/has" && "$A/both" hello ./plugins/a.mjs 2>&1)"

cat > worker.ts <<'X'
import { parentPort } from "node:worker_threads";
const n: number = 1; parentPort!.postMessage(n);
X
echo 'const n: number = 2; process.send!(n);' > job.ts
echo 'import pc from "picocolors"; const n: number = 3; console.log(typeof pc.red === "function" && n);' > task.ts
cat > work.ts <<'X'
import { fork, execFileSync } from "node:child_process";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { once } from "node:events";
if (process.argv[2] === "again") { console.log("again"); process.exit(); }
const [a] = await once(new Worker(new URL("./worker.ts", import.meta.url)), "message");
const [b] = await once(new Worker(join(import.meta.dirname, "worker.ts")), "message");
const [c] = await once(fork(join(import.meta.dirname, "job.ts")), "message");
const d = execFileSync(process.execPath, [join(import.meta.dirname, "task.ts")], { encoding: "utf8" }).trim();
const self = execFileSync(process.execPath, ["again"], { encoding: "utf8" }).trim();
const script = execFileSync(process.execPath, [process.argv[2]], { encoding: "utf8" }).trim();
console.log(a, b, c, d, self, script);
X
echo 'console.log("script", process.argv.length)' > "$E/s.js"
cap workers nub compile work.ts; ok workers-run "1 1 2 3 again script 2" "$(away "$A/work" "$E/s.js")"

mkdir -p lib; cat > lib/order.ts <<'X'
interface Order { id: number }

export function load(id: number): Order {
  throw new Error(`no order ${id}`);
}
X
printf 'import { load } from "./lib/order.ts";\n\nload(7);\n' > shop.ts
nub compile shop.ts --sourcemap > /tmp/o 2>&1 || cat /tmp/o; cap sourcemap ./shop; nub compile shop.ts --sourcemap=external > /tmp/o 2>&1; ls shop* | tr '\n' ' '; echo
printf '\0\0\1\0\1\0\1\1\0\0\1\0\30\0\60\0\0\0\26\0\0\0\50\0\0\0\1\0\0\0\2\0\0\0\1\0\30\0\0\0\0\0\10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\377\0\0\0\0\0\0' > app.ico
cap windows nub compile app.ts --platform win32-x64 --icon app.ico --metadata CompanyName=Acme

[ $N = linux-x64 ] || { m "done"; exit 0; }
m "docker"; sudo systemctl start docker 2>/dev/null; D=$W/docker; mkdir -p "$D"; cp db "$D/app"
cat > "$D/Dockerfile" <<'X'
FROM debian:stable-slim
COPY app /usr/local/bin/app
ENV XDG_CACHE_HOME=/var/cache/app
# unpacks the program, and stops a server after 10 seconds
RUN timeout 10 app; chmod -R go+rX /var/cache/app
USER nobody
CMD ["app"]
X
sudo docker build -q -t page "$D" > /tmp/d.log 2>&1 || tail -20 /tmp/d.log; ok docker "{ n: 42 }" "$(sudo docker run --rm --read-only page 2>&1)"
for i in debian:stable-slim ubuntu:24.04 fedora:latest; do ok "docker $i" "Hello, Ada!" "$(sudo docker run --rm -v "$A/app:/app:ro" $i /app Ada 2>&1 | tail -1)"; done
m "done"
