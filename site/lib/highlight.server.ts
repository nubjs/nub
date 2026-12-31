import { codeToHtml } from 'shiki';

/** Each snippet's lines as HTML, in the `vesper` theme: what goes inside the `<code>`. */
export async function highlight<Name extends string>(snippets: Record<Name, { lang: string; code: string }>): Promise<Record<Name, string>> {
  const entries = Object.entries<{ lang: string; code: string }>(snippets).map(async ([name, { lang, code }]) => {
    const html = await codeToHtml(code, { lang, theme: 'vesper' });
    return [name, html.slice(html.indexOf('<code>') + '<code>'.length, html.lastIndexOf('</code>'))];
  });
  return Object.fromEntries(await Promise.all(entries));
}
