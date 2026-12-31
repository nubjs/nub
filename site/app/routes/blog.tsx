import { Link } from 'darjeeling/components';
import { fetchGitHubStars } from 'darjeeling/page.server';
import type { Route } from 'darjeeling/route';
import { SiteShell } from '@/components/site-shell';
import { newestFirst } from '@/lib/blog.server';
import { formatDate } from '@/lib/format-date';
import { renderInlineCode } from '@/lib/inline-code';
import { ogImageUrl } from '@/lib/nav';
import { pageTags } from '@/lib/site-meta';

export async function loader() {
  return {
    stars: await fetchGitHubStars(),
    posts: newestFirst.map(({ url, data }) => ({ url, title: data.title, description: data.description, author: data.author, date: formatDate(data.date) })),
  };
}

export function meta(): Route.MetaDescriptors {
  return pageTags({
    title: 'Blog — Nub',
    description: 'Writing on Nub — the all-in-one toolkit for Node.js. Notes on the thesis, the toolchain, and what ships next.',
    path: '/blog',
    share: {
      title: 'Blog',
      ogDescription: 'Writing on Nub — the all-in-one toolkit for Node.js.',
      image: { url: ogImageUrl('Blog', 'Blog'), alt: 'Nub Blog' },
    },
  });
}

export default function BlogIndex({ loaderData }: Route.ComponentProps<typeof loader>) {
  return (
    <SiteShell stars={loaderData.stars}>
      <div className="mx-auto max-w-3xl px-6 py-24">
        <p className="eyebrow text-ember">Writing</p>
        <h1 className="mt-4 font-display text-5xl font-medium tracking-tight">
          The Nub blog
        </h1>
        <p className="mt-4 text-lg text-dk-muted-foreground">
          Notes on the toolkit, the thesis, and what ships next.
        </p>

        <div className="mt-16 space-y-2">
          {loaderData.posts.map((post) => (
            <Link
              key={post.url}
              href={post.url}
              className="group block border-t border-dk-border py-8 transition last:border-b"
            >
              <div className="flex items-center gap-3 font-mono text-xs uppercase tracking-[0.14em] text-dk-muted-foreground">
                <time>{post.date}</time>
                <span aria-hidden>·</span>
                <span>{post.author}</span>
              </div>
              <h2 className="mt-3 font-display text-2xl font-medium leading-snug transition group-hover:text-ember md:text-3xl">
                {renderInlineCode(post.title)}
              </h2>
              {post.description ? (
                <p className="mt-2 max-w-2xl text-dk-muted-foreground">
                  {post.description}
                </p>
              ) : null}
              <span className="mt-4 inline-flex items-center gap-1.5 text-sm text-sky">
                Read{' '}
                <span aria-hidden className="transition-transform group-hover:translate-x-0.5">
                  →
                </span>
              </span>
            </Link>
          ))}
        </div>
      </div>
    </SiteShell>
  );
}
