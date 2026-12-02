import { jsx as _jsx, jsxs as _jsxs } from "react/jsx-runtime";
import { SearchButton } from './search-trigger';
import { ThemeSwitch } from './theme-switch';
/*
 * The page has no bar that stays on screen, as on nub's docs: the name sits at the top of the left
 * column and the repository and theme switch at its foot. That column is the table of contents,
 * so the name is its header and the links its footer. Below xl Fumadocs hides the column and shows
 * its popover instead, so `TopRow` carries the same three things above the title, in the grid's
 * empty header row, and scrolls away with the page. The brand (the mark and the name, a link to the
 * top of the page) is the site's own; it is passed in as an element.
 */
export function GitHubIcon({ className }) {
    // The GitHub mark, as nub's site draws it.
    return (_jsx("svg", { viewBox: "0 0 24 24", fill: "currentColor", "aria-hidden": true, className: className, children: _jsx("path", { d: "M12 0C5.37 0 0 5.37 0 12c0 5.31 3.435 9.795 8.205 11.385.6.105.825-.255.825-.57 0-.285-.015-1.23-.015-2.235-3.015.555-3.795-.735-4.035-1.41-.135-.345-.72-1.41-1.23-1.695-.42-.225-1.02-.78-.015-.795.945-.015 1.62.87 1.845 1.23 1.08 1.815 2.805 1.305 3.495.99.105-.78.42-1.305.765-1.605-2.67-.3-5.46-1.335-5.46-5.925 0-1.305.465-2.385 1.23-3.225-.12-.3-.54-1.53.12-3.18 0 0 1.005-.315 3.3 1.23.96-.27 1.98-.405 3-.405s2.04.135 3 .405c2.295-1.56 3.3-1.23 3.3-1.23.66 1.65.24 2.88.12 3.18.765.84 1.23 1.905 1.23 3.225 0 4.605-2.805 5.625-5.475 5.925.435.375.81 1.095.81 2.22 0 1.605-.015 2.895-.015 3.3 0 .315.225.69.825.57A12.02 12.02 0 0 0 24 12c0-6.63-5.37-12-12-12z" }) }));
}
const linkClass = 'inline-flex items-center gap-1.5 text-sm text-fd-muted-foreground transition-colors hover:text-fd-foreground';
/** Above "On this page", in the left column. */
export function TocHeader({ brand }) {
    return _jsx("div", { className: "mb-6", children: brand });
}
/**
 * Below the entries, in the left column: the repository, then the theme switch, and under the
 * link nub's handwritten "Leave a star!" (nub/site/src/components/toc-star-nudge.tsx), its arrow
 * rising to the link's bottom middle. The column has a fixed width, so the arrow is a static
 * drawing: the link (icon and "GitHub") is about 64px wide, so its bottom middle is (32, 32) and
 * the tip sits 6px under it, at (32, 38). The note is in `--dk-star`, by default the accent that
 * carries text (`--color-fd-primary`), so it keeps its contrast in both themes.
 *
 * The note is drawn over the footer's bottom padding, which ends 8px above the window's edge. 48px
 * of padding would hold the note alone and leave it just above that edge, where the address bubble
 * Chrome shows in the window's bottom-left corner while a link is hovered (about 24px tall) covered
 * it; the 40px beyond those 48 keep the note clear of the bubble at every window height.
 */
export function TocFooter({ github }) {
    // The row holds the theme switch's 36px from the first paint: on a slow connection the browser
    // painted the row before the switch had streamed in, and the switch then grew it by 9px.
    return (_jsx("div", { className: "mt-6 border-t pt-3 pb-[88px]", children: _jsx(ThemeRow, { children: _jsx(GitHubStar, { github: github }) }) }));
}
/** A row with the theme switch at its right end. */
export function ThemeRow({ children }) {
    return (_jsxs("div", { className: "flex min-h-9 items-center justify-between gap-3", children: [children, _jsx(ThemeSwitch, {})] }));
}
/** The repository's link with its handwritten note (`TocFooter`). */
export function GitHubStar({ github }) {
    return (_jsxs("div", { className: "relative", children: [_jsxs("a", { href: github, rel: "noreferrer noopener", target: "_blank", className: `${linkClass} py-1.5`, children: ["GitHub", _jsx("span", { "aria-hidden": true, className: "dk-pages-out", children: "\u2197" })] }), _jsxs("div", { "aria-hidden": true, className: "dk-star pointer-events-none absolute left-0 top-0 select-none", children: [_jsxs("svg", { viewBox: "0 0 120 100", fill: "none", className: "absolute left-0 top-0 h-[100px] w-[120px]", children: [_jsx("path", { d: "M44 62 C 34 56, 28 48, 32 38", stroke: "currentColor", strokeWidth: "1.7", strokeLinecap: "round" }), _jsx("path", { d: "M26 46 L 32 38 L 39 45", stroke: "currentColor", strokeWidth: "1.7", strokeLinecap: "round", strokeLinejoin: "round" })] }), _jsx("span", { className: "absolute left-[50px] top-[62px] block w-fit -rotate-3 whitespace-nowrap font-[family-name:var(--font-hand)] text-lg leading-none", children: "Leave a star!" })] })] }));
}
/**
 * Under the table of contents, on a site of several pages (`DocsShell`'s `pages`), as nub's docs end
 * theirs (nub/site/src/components/toc-star-nudge.tsx): a hairline, the repository's mark and name,
 * and under them the handwritten "Leave a star!", its arrow rising to the link's bottom middle. The
 * drawing hangs from the link's own box (`.dk-toc-star-note`, style.css), so it lands on the middle
 * whatever the name's width.
 */
export function TocStar({ github }) {
    const name = github.replace(/^https?:\/\/github\.com\//, '').replace(/\/$/, '');
    return (_jsx("div", { className: "dk-toc-star", children: _jsxs("span", { className: "dk-toc-star-anchor", children: [_jsxs("a", { href: github, rel: "noreferrer noopener", target: "_blank", className: "dk-toc-star-link", children: [_jsx(GitHubIcon, { className: "size-3.5 shrink-0" }), _jsx("span", { children: name })] }), _jsxs("span", { "aria-hidden": true, className: "dk-star dk-toc-star-note", children: [_jsxs("svg", { viewBox: "0 0 120 100", fill: "none", children: [_jsx("path", { d: "M44 62 C 34 56, 28 48, 32 38" }), _jsx("path", { d: "M26 46 L 32 38 L 39 45" })] }), _jsx("span", { children: "Leave a star!" })] })] }) }));
}
/**
 * Below xl, where the left column is hidden: one row above the title, not sticky. On a `centered`
 * page, which has no left column, it stays at every width and shares both edges of the page's column.
 */
export function TopRow({ brand, github, centered, paged }) {
    const shape = paged ? 'max-w-[900px] pb-4 lg:hidden' : centered ? 'max-w-[calc(var(--dk-column)+4rem)] xl:px-8 xl:pt-8' : 'max-w-[900px] xl:hidden';
    return (_jsxs("div", { className: `[grid-area:header] mx-auto flex w-full items-center gap-3 px-4 pt-4 md:px-6 ${shape}`, children: [brand, _jsx("div", { className: "flex-1" }), _jsx(SearchButton, { className: `${linkClass} -my-2 -ml-2 -mr-2.5 p-2` }), _jsx("a", { href: github, rel: "noreferrer noopener", target: "_blank", className: linkClass, "aria-label": "GitHub", children: _jsx(GitHubIcon, { className: "size-4" }) }), _jsx(ThemeSwitch, {})] }));
}
