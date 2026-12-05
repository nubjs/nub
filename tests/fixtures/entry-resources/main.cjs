// The message ports a CommonJS entry can see among the process's resources, at its top
// level and one turn later. Plain Node shows none.
const ports = () => process.getActiveResourcesInfo().filter((r) => r === "MessagePort").length;
const top = ports();
setImmediate(() => console.log(`top=${top} immediate=${ports()}`));
