// A small tool. Its command-line library can start child processes.
import { Command } from "commander";
import chalk from "chalk";
import { z } from "zod";

const program = new Command();
program.command("greet").argument("<name>").option("--times <n>").action((name, options) => {
  const input = z.object({ name: z.string(), times: z.coerce.number() }).parse({ name, ...options });
  console.log(chalk.green(`hello, ${input.name} ${input.times}`));
});
program.parse(["node", "demo", "greet", "Ada", "--times", "3"]);
