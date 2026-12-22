import { inject, singleton } from "tsyringe";
import { TaxService } from "./tax.service";

@singleton()
export class InvoiceService {
  constructor(
    private readonly tax: TaxService,
    @inject("Currency") private readonly currency: string,
  ) {}

  total(lines: number[]): string {
    const net = lines.reduce((a, b) => a + b, 0);
    return `${this.tax.add(net).toFixed(2)} ${this.currency}`;
  }
}
