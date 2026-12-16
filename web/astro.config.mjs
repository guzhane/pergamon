import { defineConfig } from 'astro/config';

export default defineConfig({
  output: 'static',
  build: {
    format: 'directory',
  },
  redirects: {
    '/build-your-ark': '/plan',
  },
});
