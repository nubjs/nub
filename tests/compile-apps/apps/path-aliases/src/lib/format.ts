export enum Currency {
  Dollar = "USD",
  Euro = "EUR",
}

export function formatPrice(amount: number, currency: Currency): string {
  return new Intl.NumberFormat("en-US", { style: "currency", currency }).format(amount);
}
