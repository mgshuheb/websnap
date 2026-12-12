import type { Adapter, PackOptions, PackResult, TransferResult } from '@websnap/core'

export interface ManifestOptions {
  /**
   * Copy package.json and the lockfile into server builds that import
   * packages from node_modules, so the server can install production
   * dependencies. Default true.
   */
  copyManifest?: boolean
}

/** Astro: `dist/` (static) or `dist/client` + `dist/server/entry.mjs` (@astrojs/node). */
export declare function astro(options?: { outDir?: string } & ManifestOptions): Adapter
/** SvelteKit: `build/` from adapter-static or adapter-node. */
export declare function sveltekit(options?: { outDir?: string } & ManifestOptions): Adapter
/** Nuxt: `.output/` (Nitro server) or `.output/public` (`nuxi generate`). */
export declare function nuxt(options?: { outDir?: string }): Adapter
/** React Router framework mode: `build/` with a server, or `build/client` in SPA mode. */
export declare function reactRouter(options?: { buildDir?: string } & ManifestOptions): Adapter
/** Angular application builder: `dist/<project>/browser`, or the whole output with SSR. */
export declare function angular(options?: { project?: string }): Adapter

export type FrameworkName = 'astro' | 'sveltekit' | 'nuxt' | 'react-router' | 'angular'

export declare const presets: Record<FrameworkName, (options?: object) => Adapter>

/** Returns the preset whose project files are present in `dir`, if any. */
export declare function detect(dir?: string): FrameworkName | undefined

export interface PackFrameworkOptions extends PackOptions {
  /** A preset name, or 'auto' (default) to detect it. */
  framework?: FrameworkName | 'auto'
  /** Options passed to the preset, e.g. `{ outDir: 'out' }`. */
  preset?: object
  /** Destination: a directory, `ssh://host/path`, or an `s3://`, `gs://` or `azure://` location. */
  push?: string
  activate?: boolean
}

/** Snapshots a framework's production build and optionally pushes it. */
export declare function packFramework(
  projectDir?: string,
  options?: PackFrameworkOptions,
): Promise<
  PackResult & {
    framework: FrameworkName
    artifact: { root: string; runtime: Record<string, string> }
    pushed?: TransferResult
  }
>
