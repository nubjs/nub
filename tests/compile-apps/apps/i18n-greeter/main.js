const path = require("node:path");
const { cac } = require("cac");
const { I18n } = require("i18n");

const i18n = new I18n({
  locales: ["en", "de", "pt"],
  defaultLocale: "en",
  directory: path.join(__dirname, "locales"),
  updateFiles: false,
  objectNotation: true,
});

const cli = cac("greeter");
cli
  .command("greet <name>", "Say hello")
  .option("--lang <lang>", "Language", { default: "en" })
  .option("--messages <count>", "Unread messages", { default: 0 })
  .action((name, options) => {
    i18n.setLocale(options.lang);
    console.log(i18n.__("greeting.hello", { name }));
    console.log(i18n.__n("inbox", Number(options.messages)));
  });
cli.help();
cli.version("1.0.0");
cli.parse();
