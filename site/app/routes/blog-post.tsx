import { Link, type TOCItemType } from 'darjeeling/components';
import { loadPage } from 'darjeeling/page';
import { fetchGitHubStars } from 'darjeeling/page.server';
import type { Route } from 'darjeeling/route';
import { use, useMemo } from 'react';
import { blogComponents } from '@/components/blog-mdx';
import { BlogTOC } from '@/components/blog-toc';
import { SiteShell } from '@/components/site-shell';
import { posts } from '@/lib/blog.server';
import { formatDate } from '@/lib/format-date';
import { renderInlineCode, stripInlineCode } from '@/lib/inline-code';
import { ogImageUrl } from '@/lib/nav';
import { pageTags } from '@/lib/site-meta';

/**
 * A post, at `/blog/<slug>`, and at `/blog/hn/<slug>` under its `hnTitle`: vercel.json sends a visit
 * to `/blog/<slug>?hn` there, so a title scraper sees the second title and nothing flashes. Both name
 * the post's own address as canonical.
 */
export async function loader({ request, params }: Route.LoaderArgs) {
  const post = posts.find(({ slugs }) => slugs[0] === params.slug);
  if (!post) throw new Response('Not found', { status: 404 });
  const { title, description, author, date, hnTitle } = post.data;
  const hn = new URL(request.url).pathname.startsWith('/blog/hn/');
  return {
    path: post.path,
    url: post.url,
    title: (hn && hnTitle) || title,
    description,
    author,
    date: formatDate(date),
    published: new Date(date).toISOString(),
    stars: await fetchGitHubStars(),
  };
}

export function meta({ loaderData }: Route.MetaArgs<typeof loader>): Route.MetaDescriptors {
  const title = stripInlineCode(loaderData.title);
  return [
    ...pageTags({
      title: `${title} — Nub`,
      description: loaderData.description,
      path: loaderData.url,
      type: 'article',
      share: { title, image: { url: ogImageUrl(title, 'Blog'), alt: title } },
    }),
    { property: 'article:published_time', content: loaderData.published },
    { property: 'article:author', content: loaderData.author },
  ];
}

export default function BlogPost({ loaderData }: Route.ComponentProps<typeof loader>) {
  // A link to a heading renders the route again with the same data, and the post is the same.
  const article = useMemo(() => <Article post={loaderData} />, [loaderData]);
  return <SiteShell stars={loaderData.stars}>{article}</SiteShell>;
}

function Article({ post }: { post: Route.ComponentProps<typeof loader>['loaderData'] }) {
  const { default: Content, toc: headings } = use(loadPage(post.path, 'blog'))[0]!;
  // The contents start at the post's own highest heading.
  const rootDepth = Math.min(...headings.map((item) => item.depth));
  const toc = headings.map((item) => ({ ...item, depth: item.depth - rootDepth + 2 }));

  return (
    /* Centered shell. At lg+ it widens to make room for a right gutter that
       holds the sticky TOC; below lg it stays a single readable column. The
       article keeps its max-w-3xl measure in both cases. The blog has no left
       sidebar, so unlike the docs the gutter fits from lg (1024px): 14rem
       there with the article column giving way, 16rem from 80rem. */
    <div className="mx-auto w-full min-w-0 max-w-3xl px-6 py-20 lg:grid lg:max-w-6xl lg:grid-cols-[minmax(0,1fr)_14rem] lg:gap-10 wide:grid-cols-[minmax(0,1fr)_16rem] wide:gap-12">
      <div className="min-w-0 lg:max-w-3xl">
        <Link
          href="/blog"
          className="font-mono text-xs uppercase tracking-[0.14em] text-dk-muted-foreground transition hover:text-ember"
        >
          ← Blog
        </Link>

        <header className="mt-8 border-b border-dk-border pb-10">
          <div className="flex items-center gap-3 font-mono text-xs uppercase tracking-[0.14em] text-ember">
            <time>{post.date}</time>
            <span aria-hidden className="text-dk-muted-foreground">
              ·
            </span>
            <span className="text-dk-muted-foreground">{post.author}</span>
          </div>
          {/* Leading is set above the display face's tight default: a two-line
              title reads cramped otherwise, and an inline-code chip in the
              title is taller than the text line box it sits on. */}
          <h1 className="mt-5 font-display text-4xl font-medium leading-[1.2] tracking-tight md:text-5xl">
            {renderInlineCode(post.title)}
          </h1>
          {post.description ? (
            <p className="mt-5 text-xl leading-relaxed text-dk-muted-foreground">
              {post.description}
            </p>
          ) : null}
        </header>

        {/* Below lg there's no gutter, so keep the collapsible in-body TOC as
            the fallback; hide it once the sticky gutter TOC takes over. */}
        {toc.length > 0 ? <InlineTOC toc={toc} /> : null}

        <article className="blog-prose mt-10">
          <Content components={blogComponents} />
        </article>
      </div>

      {/* Sticky right-gutter TOC — lg+ only (no room for a gutter below that). */}
      {toc.length > 0 ? (
        <aside className="sticky top-24 hidden h-[calc(100vh-8rem)] flex-col overflow-hidden lg:flex">
          <BlogTOC toc={toc} />
        </aside>
      ) : null}
    </div>
  );
}

function InlineTOC({ toc }: { toc: TOCItemType[] }) {
  return (
    <details className="nub-inline-toc mt-8 rounded-lg border bg-dk-card text-dk-card-foreground lg:hidden">
      <summary className="inline-flex w-full items-center justify-between px-4 py-2.5 font-medium">
        Table of Contents
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2}
          strokeLinecap="round"
          strokeLinejoin="round"
          className="size-4 transition-transform duration-200"
          aria-hidden
        >
          <path d="m6 9 6 6 6-6" />
        </svg>
      </summary>
      <div className="flex flex-col p-4 pt-0 text-sm text-dk-muted-foreground">
        {toc.map((item) => (
          <a key={item.url} href={item.url} className="border-s py-1.5 hover:text-dk-accent-foreground" style={{ paddingInlineStart: 12 * Math.max(item.depth - 1, 0) }}>
            {item.title}
          </a>
        ))}
      </div>
    </details>
  );
}
