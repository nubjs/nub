const pino = require("pino");

const logger = pino({
  transport: {
    target: "pino-pretty",
    options: { colorize: false, ignore: "pid,hostname,time" },
  },
});

logger.info("hi");
logger.warn({ user: { id: 7 } }, "careful");
logger.error("out of range");
