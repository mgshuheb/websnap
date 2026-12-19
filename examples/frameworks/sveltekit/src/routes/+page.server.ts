import { building } from '$app/environment';

// Prerendered at build time for the static build (WEBSNAP_EXAMPLE_MODE=static).
export const prerender = process.env.WEBSNAP_EXAMPLE_MODE === 'static';

export function load() {
	return { rendered: building ? 'at build time' : 'on the server' };
}
