import config from "@config";
import { formatPrice, Currency } from "@/lib/format";

console.log(config.name, formatPrice(1234.5, Currency.Euro));
