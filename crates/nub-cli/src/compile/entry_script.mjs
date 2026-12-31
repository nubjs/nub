/* imports */
const load = () => {
  const NAME = "/* name */";
  const { getBuiltinModule } = process;
  const fs = getBuiltinModule("node:fs");
  const vm = getBuiltinModule("node:vm");
  const { crc32 } = getBuiltinModule("node:zlib");
  const { clearTimeout, setTimeout } = getBuiltinModule("node:timers");
  // Node's own cache directory for this program, or nothing when the user, a coverage
  // run or an unwritable home turned it off. Its name already carries the Node version,
  // the V8 flags, the architecture and the user.
  const directory = process.env.NODE_V8_COVERAGE
    ? undefined
    : getBuiltinModule("node:module").getCompileCacheDir();
  const file = directory && `${directory}/nub-/* key */`;
  let cachedData;
  try {
    const stored = file && fs.readFileSync(file);
    const data = stored.subarray(0, -4);
    if (crc32(data) === stored.readUInt32LE(data.length)) cachedData = data;
  } catch {}
  const script = new vm.Script(/* read */, {
    filename: import.meta.url,
    cachedData,
    importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER,
  });
  if (
    file &&
    (cachedData === undefined || script.cachedDataRejected) &&
    process.env.NODE_COMPILE_CACHE_READONLY !== "1"
  ) {
    // Once: when the program ends, or 100 ms after its start for a server, which a signal
    // usually stops. The first timer runs when the program has nothing left to do at once.
    const save = () => {
      process.off("exit", save);
      clearTimeout(timer);
      const staged = `${file}.${process.pid}.${process.hrtime.bigint()}`;
      try {
        // V8 trusts the bytes it is given, and a power loss can leave a file with its
        // full length and none of its content, so the last four are a checksum.
        const data = script.createCachedData();
        const checksum = Buffer.allocUnsafe(4);
        checksum.writeUInt32LE(crc32(data));
        fs.writeFileSync(staged, Buffer.concat([data, checksum]), { mode: 0o600 });
        fs.renameSync(staged, file);
      } catch {
        // This runs in the user's program, which must not end because of a cache.
        try {
          fs.rmSync(staged, { force: true });
        } catch {}
      }
    };
    let timer = setTimeout(() => (timer = setTimeout(save, 100).unref())).unref();
    process.on("exit", save);
  }
  return script.runInThisContext();
};
/* call */
