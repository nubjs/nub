import { Command } from "commander";
import chalk from "chalk";
import { z } from "zod";

const Options = z.object({
  times: z.coerce.number().int().positive().max(10),
  shout: z.boolean().default(false),
});

const program = new Command();

program.name("greeter").description("Greets people").version("1.2.3");

program
  .command("greet")
  .description("greet someone")
  .argument("<name>", "who to greet")
  .option("-t, --times <number>", "how many times", "1")
  .option("--shout", "use upper case")
  .action((name: string, raw: unknown) => {
    const parsed = Options.safeParse(raw);
    if (!parsed.success) {
      console.log(chalk.red(z.prettifyError(parsed.error)));
      process.exitCode = 2;
      return;
    }
    for (let i = 1; i <= parsed.data.times; i++) {
      const line = `${i}. Hello, ${name}!`;
      console.log(chalk.green(parsed.data.shout ? line.toUpperCase() : line));
    }
  });

program.parse();
