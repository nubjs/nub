import type { ReactNode } from 'react';
/**
 * A note set apart from the prose: a flat card whose header bar, ruled off like a code block's
 * title bar, holds an amber icon and the label (the title, or "Note"; "Warning" for a warning), and
 * the text below it two sizes under the body's and a step dimmer, so it reads as an aside. In place
 * of Fumadocs' callout, a shadowed card with a thin bar inside its own border, a blue icon and small
 * grey text, dropped on 2026-10-21. A note's icon is a lightbulb: an amber
 * circled "i" read as an exclamation mark, a warning, and amber on a lightbulb reads as light. It
 * takes Fumadocs' props, so a page's `<Callout>` and `<Callout title>` keep working; a part of a
 * title between backticks is code, as in Markdown.
 */
export declare function Callout({ title, type, children }: {
    title?: string;
    type?: 'info' | 'idea' | 'success' | 'warn' | 'warning' | 'error';
    children: ReactNode;
}): import("react").JSX.Element;
