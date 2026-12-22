import { describe } from "@app/describe";
import { parseServices } from "@app/lib";
import services from "#data";

for (const service of parseServices(services)) console.log(describe(service));

try {
  parseServices([{ name: "bad", kind: "tcp", port: "x" }]);
} catch (error) {
  console.log((error as Error).name, (error as Error).message);
}
