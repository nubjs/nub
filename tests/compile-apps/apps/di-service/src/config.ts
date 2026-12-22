import path from "node:path";
import convict from "convict";

export const config = convict({
  currency: { doc: "Billing currency", format: ["EUR", "USD"], default: "USD", env: "BILLING_CURRENCY" },
  tax: { rate: { doc: "Tax rate", format: Number, default: 0 } },
});

config.loadFile(path.join(__dirname, "../config/default.json"));
config.validate({ allowed: "strict" });
