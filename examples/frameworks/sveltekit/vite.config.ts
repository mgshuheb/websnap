import nodeAdapter from '@sveltejs/adapter-node';
import staticAdapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

export default defineConfig({
	plugins: [
		sveltekit({
			compilerOptions: {
				// Force runes mode for the project, except for libraries. Can be removed in svelte 6.
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},

			// WEBSNAP_EXAMPLE_MODE=static prerenders a static site with
			// adapter-static instead of building a Node server; e2e/frameworks.sh
			// builds and serves both.
			adapter: process.env.WEBSNAP_EXAMPLE_MODE === 'static' ? staticAdapter() : nodeAdapter()
		})
	]
});
