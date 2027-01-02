/** A post's date as its page shows it, `November 12, 2026`: the date as written, whatever the reader's time zone. */
export function formatDate(date: string): string {
  return new Date(date).toLocaleDateString('en-US', { year: 'numeric', month: 'long', day: 'numeric', timeZone: 'UTC' });
}
