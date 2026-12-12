import type { Adapter, PackOptions, PackResult, TransferResult } from '@websnap/core'

/** Returns a Next.js config with `output: 'standalone'`. */
export declare function withWebSnap<T extends object>(nextConfig?: T): T & { output: 'standalone' }

/**
 * Copies `.next/static` and `public` into the standalone output so it runs on
 * its own. Returns the directory to snapshot and the server entry relative to it.
 */
export declare function prepareStandalone(
  projectDir?: string,
  options?: { distDir?: string },
): { root: string; appDir: string; server: string }

export interface PackNextOptions extends PackOptions {
  distDir?: string
  /** Where to push: a local directory, `ssh://host/path`, or a bucket (`s3://`, `gs://`, `azure://`). */
  push?: string
  activate?: boolean
}

/** Prepares the standalone output, snapshots it and optionally pushes it. */
export declare function packNext(
  projectDir?: string,
  options?: PackNextOptions,
): Promise<PackResult & { root: string; server: string; pushed?: TransferResult }>

/** Next.js standalone adapter for `packArtifact` from @websnap/core. */
export declare const adapter: Adapter
