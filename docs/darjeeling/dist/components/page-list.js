'use client';
import { jsx as _jsx, jsxs as _jsxs, Fragment as _Fragment } from "react/jsx-runtime";
import { Fragment, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ThemeRow } from './chrome';
import { Link } from './link';
import { SearchField } from './search-trigger';
/** Every page of the list in reading order: each page, then the pages under it. */
export const pagesOf = (groups) => groups.flatMap((group) => group.items.flatMap((item) => [item, ...(item.items ?? [])]));
/*
 * The page being read is kept in view in the list, which otherwise opens at its top: a site with
 * more pages than a window shows would mark a page low in the list out of sight. When the mark is
 * out of the list's view, the list (not the window) scrolls to put it in the middle; when it is in
 * view, nothing moves, so picking a page the list shows leaves the list where it was. The column
 * does this from the first paint, by a script after the list, run as the page is parsed, and after
 * each navigation; the sheet each time it opens.
 */
const CENTER_CURRENT = `var item = list && list.querySelector('[aria-current="page"]');
if (!item) return;
var box = list.getBoundingClientRect(), at = item.getBoundingClientRect();
if (at.top < box.top || at.bottom > box.bottom) list.scrollTop += at.top - box.top - (box.height - at.height) / 2;`;
const centerCurrent = new Function('list', CENTER_CURRENT);
const CENTER_COLUMN_SCRIPT = `try { (function (list) { ${CENTER_CURRENT} })(document.currentScript.previousElementSibling); } catch (e) {}`;
function Groups({ list, onPick }) {
    const entry = (item) => (_jsxs(Link, { href: item.href, className: "dk-pages-item", "aria-current": item.href === list.current ? 'page' : undefined, onClick: onPick, children: [item.code ? _jsx("code", { children: item.title }) : item.title, item.badge ? _jsx("span", { className: "dk-pages-badge", children: item.badge }) : null, item.chip ? _jsx("code", { className: "dk-pages-chip", children: item.chip }) : null, item.external ? (_jsx("span", { "aria-hidden": true, className: "dk-pages-out", children: "\u2197" })) : null] }, item.href));
    return (_jsx("nav", { className: "dk-pages", "aria-label": "Pages", children: list.groups.map((group, i) => (_jsxs("div", { className: "dk-pages-group", children: [group.label ? _jsx("div", { className: "dk-pages-label", children: group.label }) : null, group.items.map((item) => (_jsxs(Fragment, { children: [entry(item), item.items?.length ? _jsx("div", { className: "dk-pages-sub", children: item.items.map(entry) }) : null] }, item.href)))] }, group.label ?? i))) }));
}
function Foot({ list, github }) {
    return (_jsxs("div", { className: "dk-pages-foot", children: [list.linksLabel && list.links?.length ? _jsx("div", { className: "dk-pages-label", children: list.linksLabel }) : null, list.links?.map((link) => (_jsxs("a", { href: link.href, className: "dk-pages-link", children: [link.title, _jsx("span", { "aria-hidden": true, className: "dk-pages-out", children: "\u2197" })] }, link.href))), _jsx(ThemeRow, { children: _jsxs("a", { href: github, rel: "noreferrer noopener", target: "_blank", className: "dk-pages-link", children: ["GitHub", _jsx("span", { "aria-hidden": true, className: "dk-pages-out", children: "\u2197" })] }) })] }));
}
/**
 * The left column: the name, the search field on a site with search, then the pages and after them
 * the links away from the docs, the theme switch and the note under the repository's link, all of
 * which scroll together, the name with the pages rather than pinned over them, and the foot rather
 * than pinned to the column's foot.
 */
export function PageListColumn({ list, brand, github }) {
    const scroll = useRef(null);
    useLayoutEffect(() => centerCurrent(scroll.current), [list.current]);
    return (_jsxs("aside", { id: "dk-page-list", children: [_jsxs("div", { ref: scroll, className: "dk-pages-scroll", children: [_jsx("div", { className: "dk-pages-brand", children: brand }), _jsx(SearchField, {}), _jsx(Groups, { list: list }), _jsx(Foot, { list: list, github: github })] }), _jsx("script", { dangerouslySetInnerHTML: { __html: CENTER_COLUMN_SCRIPT } })] }));
}
function MenuIcon({ open }) {
    return (_jsx("svg", { viewBox: "0 0 24 24", width: "18", height: "18", fill: "none", stroke: "currentColor", strokeWidth: "2", strokeLinecap: "round", "aria-hidden": "true", children: open ? _jsx("path", { d: "M18 6 6 18M6 6l12 12" }) : _jsx("path", { d: "M4 6h16M4 12h16M4 18h16" }) }));
}
/**
 * Below 64rem, where the left column is gone: the left end of the sticky strip above the page, the
 * current page's name, which opens the same list full screen. The strip's other half is the
 * headings' popover, whose trigger leaves room for this button (style.css).
 */
export function PageListMenu({ list, brand, github, title }) {
    const [open, setOpen] = useState(false);
    const scroll = useRef(null);
    useLayoutEffect(() => {
        if (open)
            centerCurrent(scroll.current);
    }, [open]);
    useEffect(() => {
        if (!open)
            return;
        const { overflow } = document.body.style;
        document.body.style.overflow = 'hidden';
        return () => {
            document.body.style.overflow = overflow;
        };
    }, [open]);
    return (_jsxs(_Fragment, { children: [_jsxs("button", { type: "button", className: "dk-pages-menu", "aria-expanded": open, "aria-label": "Open the list of pages", onClick: () => setOpen(true), children: [_jsx(MenuIcon, {}), _jsx("span", { children: title })] }), open ? (_jsxs("div", { className: "dk-pages-sheet", role: "dialog", "aria-modal": "true", "aria-label": "Pages", children: [_jsxs("div", { className: "dk-pages-sheet-head", children: [brand, _jsx("button", { type: "button", "aria-label": "Close the list of pages", onClick: () => setOpen(false), children: _jsx(MenuIcon, { open: true }) })] }), _jsxs("div", { ref: scroll, className: "dk-pages-scroll", children: [_jsx(SearchField, { onOpen: () => setOpen(false) }), _jsx(Groups, { list: list, onPick: () => setOpen(false) }), _jsx(Foot, { list: list, github: github })] })] })) : null] }));
}
