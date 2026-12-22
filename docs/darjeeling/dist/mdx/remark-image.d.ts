/** An mdast node, as loosely as the plugin reads it. */
type Node = any;
type File = {
    dirname?: string;
};
/** `useImport`: an image file is imported as a module (the bundler's case), not measured. */
export declare function remarkImage({ useImport, publicDir }?: {
    useImport?: boolean;
    publicDir?: string;
}): (tree: Node, file: File) => Promise<void>;
export {};
