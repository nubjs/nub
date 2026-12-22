import * as v from "valibot";

const Service = v.variant("kind", [
  v.object({ kind: v.literal("http"), name: v.string(), url: v.pipe(v.string(), v.url()) }),
  v.object({ kind: v.literal("tcp"), name: v.string(), port: v.number() }),
  v.object({ kind: v.literal("cron"), name: v.string(), at: v.pipe(v.string(), v.isoTimestamp()) }),
]);

export type Service = v.InferOutput<typeof Service>;
export const parseServices = (input: unknown): Service[] => v.parse(v.array(Service), input);
