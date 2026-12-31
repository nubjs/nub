import { DESCRIPTION } from '@/lib/site-meta';

export function loader() {
  return Response.json(
    {
      name: 'Nub',
      short_name: 'Nub',
      description: DESCRIPTION,
      start_url: '/',
      display: 'standalone',
      theme_color: '#100f0d',
      background_color: '#100f0d',
      icons: [
        { src: '/icon-192.png', sizes: '192x192', type: 'image/png' },
        { src: '/icon-512.png', sizes: '512x512', type: 'image/png' },
        { src: '/icon-maskable-512.png', sizes: '512x512', type: 'image/png', purpose: 'maskable' },
      ],
    },
    { headers: { 'Content-Type': 'application/manifest+json' } },
  );
}
