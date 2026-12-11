export type CommentSource = {
    file: string;
    startLine: number;
    endLine: number;
};
export type TextQuoteSelector = {
    exact: string;
    prefix: string;
    suffix: string;
};
export type InlineComment = {
    id: string;
    pathname: string;
    body: string;
    quote: TextQuoteSelector;
    headingId?: string;
    source?: CommentSource;
    resolved: boolean;
    createdAt: string;
    updatedAt: string;
};
export type AgentResolutionStatus = 'addressed' | 'wontfix';
export type AgentResolution = {
    status: AgentResolutionStatus;
    note?: string;
    at: string;
};
export type CommentsStore = {
    version: 1;
    comments: InlineComment[];
};
export type CommentsPayload = {
    comments: InlineComment[];
    agent: Record<string, AgentResolution>;
};
