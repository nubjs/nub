import "reflect-metadata";
import { container } from "tsyringe";
import { config } from "./config";
import { InvoiceService } from "./invoice.service";

container.register("Currency", { useValue: config.get("currency") });

const service = container.resolve(InvoiceService);
console.log(service.total([10, 32.5]));
console.log(service === container.resolve(InvoiceService), service.constructor.name);
