const cluster = require("node:cluster"); process.send({ w: cluster.isWorker, id: cluster.worker?.id, argv: process.argv.slice(1) }, () => process.disconnect());
