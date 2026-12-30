const { shared } = require("./shared.cjs");
process.send(`job ${shared}`);
