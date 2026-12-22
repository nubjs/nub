import { TZDate } from "@date-fns/tz";
import { format } from "date-fns";
import { match } from "ts-pattern";
import type { Service } from "@app/lib";

export const describe = (service: Service): string =>
  match(service)
    .with({ kind: "http" }, (s) => `${s.name}: GET ${new URL(s.url).host}`)
    .with({ kind: "tcp" }, (s) => `${s.name}: port ${s.port}`)
    .with({ kind: "cron" }, (s) => `${s.name}: ${format(new TZDate(s.at, "Europe/Berlin"), "yyyy-MM-dd HH:mm xxx")}`)
    .exhaustive();
