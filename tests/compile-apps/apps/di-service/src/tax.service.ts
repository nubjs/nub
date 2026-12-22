import { injectable } from "tsyringe";
import { config } from "./config";

@injectable()
export class TaxService {
  add(net: number): number {
    return net * (1 + config.get("tax.rate"));
  }
}
