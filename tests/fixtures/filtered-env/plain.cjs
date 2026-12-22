// What a launch in compat mode sees: the user's preloads, and none of Nub's files.
const { LABEL, NODE_OPTIONS = "" } = process.env;
const vanilla = !/[\\/]preload(-chain\.[\w.-]+)?\.[cm]js/.test(NODE_OPTIONS);
console.log(`report ${LABEL} ${process.version} ${globalThis.preloads} ${vanilla ? "vanilla" : NODE_OPTIONS}`);
