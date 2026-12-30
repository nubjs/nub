// `process.exit()` in the middle of a program is no unsettled top-level await.
console.log("ok:ends");
process.exit();
