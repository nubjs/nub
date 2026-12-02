import { type ProcessorOptions } from '@mdx-js/mdx';
/** A schema of the Standard Schema interface (zod's, valibot's, arktype's), as far as a compile uses one. */
export type StandardSchema<Output = unknown> = {
    readonly '~standard': {
        readonly version: 1;
        readonly vendor: string;
        readonly validate: (value: unknown) => StandardResult<Output> | Promise<StandardResult<Output>>;
        readonly types?: {
            readonly input: unknown;
            readonly output: Output;
        };
    };
};
type StandardResult<Output> = {
    readonly value: Output;
    readonly issues?: undefined;
} | {
    readonly issues: readonly {
        readonly message: string;
        readonly path?: readonly unknown[];
    }[];
};
/** Which compile the options are for: the bundler's module, or a function body run at run time. */
export type Environment = 'bundler' | 'runtime';
/** A collection's MDX options for an environment (`docsMdxOptions`). */
export type MdxOptionsFn = (environment: Environment) => ProcessorOptions | Promise<ProcessorOptions>;
/** A collection as the compile sees it. */
export type CompileCollection = {
    name: string;
    schema?: StandardSchema;
    mdx: MdxOptionsFn;
};
/** A file's YAML frontmatter and the content after it. */
export declare function frontmatter(input: string): {
    matter: string;
    data: Record<string, unknown>;
    content: string;
};
/** Compiles a collection's files, with one processor per collection and format, made on first use. */
export declare function createCompiler({ root, development }: {
    root: string;
    development: boolean;
}): (source: string, filePath: string, collection: CompileCollection, addDependency: (file: string) => void) => Promise<{
    code: string;
    map: import("vfile").Map | null | undefined;
}>;
export {};
