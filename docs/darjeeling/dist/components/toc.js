'use client';
import { jsx as _jsx, jsxs as _jsxs } from "react/jsx-runtime";
import { createContext, use, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import * as Primitive from './anchors';
/*
 * The table of contents' entries, as Fumadocs UI 16.15.1 draws them
 * (components/toc/clerk.tsx and components/toc/default.tsx, MIT; see THIRD_PARTY_LICENSES): a thin
 * line that steps in with each level, and over it the stretch of line beside the headings in view,
 * in the accent. The column draws Fumadocs' "clerk" style, whose line steps in at an angle; the
 * popover its default style, whose line curves, with a dot that runs along it to the last heading in
 * view. The headings in view come from ./anchors.tsx.
 */
const ItemsContext = createContext([]);
/** The entries, for the column and the popover; `AnchorProvider` watches their headings. */
export function TOCProvider({ toc, children }) {
    return (_jsx(ItemsContext, { value: toc, children: _jsx(Primitive.AnchorProvider, { toc: toc, children: children }) }));
}
export const useTOCItems = () => use(ItemsContext);
/** The entries' scrolling box, faded at both ends. */
export function TOCScrollArea({ children }) {
    const ref = useRef(null);
    return (_jsx("div", { ref: ref, className: "relative min-h-0 text-sm ms-px overflow-auto overscroll-contain [scrollbar-width:none] mask-[linear-gradient(to_bottom,transparent,white_16px,white_calc(100%-16px),transparent)] py-3", children: _jsx(Primitive.ScrollProvider, { containerRef: ref, children: children }) }));
}
/** Where the line runs beside an entry of each depth, and where the entry's text starts. */
const lineOffset = (depth, curved) => (depth <= 2 ? 8 : depth === 3 ? (curved ? 16 : 20) : curved ? 24 : 32);
const itemOffset = (depth) => (depth <= 2 ? 20 : depth === 3 ? 32 : 44);
/** The entries over the accent's stretch of line, which follows the headings in view. */
export function TOCItems({ curved, onClickItem }) {
    const ref = useRef(null);
    const items = useTOCItems();
    const [track, setTrack] = useState(null);
    const measure = useCallback(() => {
        const container = ref.current;
        if (!container || container.clientHeight === 0)
            return;
        if (items.length === 0)
            return setTrack(null);
        let width = 0;
        let height = 0;
        let d = '';
        const positions = [];
        for (const item of items) {
            const element = container.querySelector(`a[href="${item.url}"]`);
            if (!element)
                continue;
            const styles = getComputedStyle(element);
            const x = lineOffset(item.depth, curved) + 0.5;
            const top = element.offsetTop + parseFloat(styles.paddingTop);
            const bottom = element.offsetTop + element.clientHeight - parseFloat(styles.paddingBottom);
            width = Math.max(x + 8, width);
            height = Math.max(height, bottom);
            if (positions.length === 0)
                d += ` M${x} ${top} L${x} ${bottom}`;
            else {
                const [, upperBottom, upperX] = positions[positions.length - 1];
                d += curved ? ` C ${upperX} ${top - 4} ${x} ${upperBottom + 4} ${x} ${top} L${x} ${bottom}` : ` L ${upperX} ${upperBottom} ${x} ${top} L${x} ${bottom}`;
            }
            positions.push([top, bottom, x]);
        }
        // For the dot: how far along the line each entry's stretch starts and ends.
        const lengths = [];
        if (curved) {
            const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
            path.setAttribute('d', d);
            const total = path.getTotalLength();
            positions.forEach(([top, bottom], i) => {
                let at = i > 0 ? lengths[i - 1][1] + (top - positions[i - 1][1]) : top;
                while (at < total && path.getPointAtLength(at).y < top)
                    at++;
                lengths.push([at, at + bottom - top]);
            });
        }
        setTrack({
            content: _jsx("path", { d: d, className: "stroke-fd-primary", strokeWidth: "1", fill: "none" }),
            width,
            height,
            d,
            positions: positions.map(([top, bottom]) => [top, bottom]),
            lengths,
        });
    }, [items, curved]);
    useEffect(() => {
        const container = ref.current;
        if (!container)
            return;
        const observer = new ResizeObserver(measure);
        observer.observe(container);
        measure();
        return () => observer.unobserve(container);
    }, [measure]);
    return (_jsxs("div", { ref: ref, className: "relative flex flex-col", children: [track && _jsx(ThumbTrack, { track: track, curved: curved }), items.length === 0 && _jsx("div", { className: "rounded-lg border bg-fd-card p-3 text-xs text-fd-muted-foreground", children: "No Headings" }), items.map((item) => (_jsx(TOCItem, { item: item, curved: curved, onClick: onClickItem }, item.url)))] }));
}
/**
 * The accent's stretch: the whole line drawn once, clipped to the active entries; on the curved
 * line, a dot at the end of the stretch the reader is moving toward.
 */
function ThumbTrack({ track, curved }) {
    const ref = useRef(null);
    const previous = useRef(null);
    const toc = Primitive.useTOC();
    const clip = (items) => {
        const start = items.findIndex((item) => item.active);
        if (start === -1)
            return {};
        const end = items.findLastIndex((item) => item.active);
        const out = { '--track-top': `${track.positions[start][0]}px`, '--track-bottom': `${track.positions[end][1]}px` };
        if (curved) {
            const prev = previous.current;
            const up = prev ? prev.start > start || prev.end > end || (prev.start === start && prev.end === end && prev.up) : false;
            previous.current = { start, end, up };
            out['--offset-distance'] = up ? `${track.lengths[start][0]}px` : `${track.lengths[end][1]}px`;
            out['--opacity'] = '1';
        }
        return out;
    };
    Primitive.useTOCListener((items) => {
        const element = ref.current;
        if (!element)
            return;
        for (const [k, v] of Object.entries(clip(items)))
            element.style.setProperty(k, v);
    });
    return (_jsxs("div", { ref: ref, className: "absolute top-0 inset-s-0 origin-center rtl:-scale-x-100", style: { width: track.width, height: track.height, ...clip(toc.get()) }, children: [_jsx("svg", { xmlns: "http://www.w3.org/2000/svg", viewBox: `0 0 ${track.width} ${track.height}`, className: "absolute transition-[clip-path]", style: {
                    width: track.width,
                    height: track.height,
                    clipPath: 'polygon(0 var(--track-top,0), 100% var(--track-top,0), 100% var(--track-bottom,0), 0 var(--track-bottom,0))',
                }, children: track.content }), curved && (_jsx("div", { className: "absolute left-0 size-1 bg-fd-primary rounded-full [offset-distance:var(--offset-distance,0)] opacity-(--opacity,0) transition-[opacity,offset-distance]", style: { offsetPath: `path("${track.d}")` } }))] }));
}
const ITEM = 'prose relative py-1.5 text-sm scroll-m-4 text-fd-muted-foreground hover:text-fd-accent-foreground transition-colors wrap-anywhere data-[active=true]:text-fd-primary';
/** One entry, with its piece of the grey line, which bends where the depth changes. */
function TOCItem({ item, curved, onClick }) {
    const items = useTOCItems();
    const { first, last, svg } = useMemo(() => {
        const index = items.indexOf(item);
        const first = index === 0;
        const last = index === items.length - 1;
        const l1 = lineOffset(item.depth, curved);
        const l0 = first ? l1 : lineOffset(items[index - 1].depth, curved);
        const l2 = last ? l1 : lineOffset(items[index + 1].depth, curved);
        const bend = curved ? `M ${l0 + 0.5} 0 C ${l0 + 0.5} 8 ${l1 + 0.5} 4 ${l1 + 0.5} 12` : `M ${l0 + 0.5} 0 L ${l0 + 0.5} 0 ${l1 + 0.5} 12`;
        const svg = (_jsxs("svg", { xmlns: "http://www.w3.org/2000/svg", className: l1 !== l2
                ? 'absolute -top-1.5 inset-s-0 -z-1 rtl:-scale-x-100 h-full bottom-1.5'
                : 'absolute -top-1.5 inset-s-0 bottom-0 h-[calc(100%+--spacing(1.5))] -z-1 rtl:-scale-x-100', style: { width: Math.max(l0, l1) + 9 }, children: [l0 !== l1 && _jsx("path", { d: bend, stroke: "black", strokeWidth: "1", fill: "none", className: "stroke-fd-foreground/10" }), _jsx("line", { x1: l1 + 0.5, y1: l0 === l1 ? '6' : '12', x2: l1 + 0.5, y2: "100%", strokeWidth: "1", className: "stroke-fd-foreground/10" })] }));
        return { first, last, svg };
    }, [items, item, curved]);
    return (_jsxs(Primitive.TOCItem, { href: item.url, onClick: onClick, className: [ITEM, first && 'pt-0', last && 'pb-0'].filter(Boolean).join(' '), style: { paddingInlineStart: itemOffset(item.depth) }, children: [svg, item.title] }));
}
