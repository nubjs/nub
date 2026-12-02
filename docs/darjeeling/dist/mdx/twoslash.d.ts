/**
 * A package to mount into every Twoslash block as `node_modules/<name>`, read from its own source:
 * a content mapper's site types its examples with the package's real types and docs. `root` is the
 * package's directory (holding its package.json); `entries` are its source files, from which every
 * module reached through a relative `import … from "./x.ts"` is mounted too.
 */
export type MountedPackage = {
    name: string;
    root: string;
    entries: string[];
};
export declare function mountPackage({ name, root, entries }: MountedPackage): Record<string, string>;
export type DocsTwoslashOptions = {
    /** Packages mounted into every block from their source (`mountPackage`). */
    packages?: MountedPackage[];
    /** Compiler options for every block, over `noEmit` and `allowImportingTsExtensions`. */
    compilerOptions?: Record<string, unknown>;
    /** A last rewrite of each hover's text, after Shiki's default processing. */
    processHoverInfo?: (info: string) => string;
    /** Documentation longer than this many characters is left out of a popup (default 400). */
    docsLimit?: number;
};
/** The options every block is checked with; scripts and tests reach Twoslash through these too. */
export declare function twoslashOptions({ packages, compilerOptions }?: DocsTwoslashOptions): {
    extraFiles: Record<string, string>;
    compilerOptions: {
        allowImportingTsExtensions: boolean;
        noEmit: boolean;
    };
};
/**
 * Shiki's Twoslash transformer (./twoslash-transformer.ts) with the site's options, a cache on disk, the `@hover` directive,
 * shorter popups, and each error's message in a pinned card under its line.
 *
 * Each block's result is kept on disk under a hash of its code, which holds its hidden setup, so
 * the dev server checks again only the blocks an edit changed: without it every compile checked every
 * block, and the dev server's memory grew by gigabytes per edit until it stopped (Reylo's site,
 * 2026-10-11). The directory is named for everything else a result depends on (the mounted
 * packages' source, the compiler options, the site's dependencies), so none of it can go stale.
 */
export declare function docsTwoslash(options?: DocsTwoslashOptions): import("shiki").ShikiTransformer;
