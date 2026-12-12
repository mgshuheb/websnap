import type { Plugin } from 'vite'
import type { PackResult } from '@websnap/core'

export interface WebSnapViteOptions {
  /** Set to false to skip snapshotting. Also disabled by `WEBSNAP_DISABLE=1`. */
  enabled?: boolean
  /** Content store directory. Defaults to `$WEBSNAP_STORE`, then the per-user cache directory. */
  store?: string
  /** Reference name for the new snapshot. */
  name?: string
  exclude?: string[]
  include?: string[]
  /** Secret key file to sign the snapshot with. */
  signingKey?: string
  /** Write a portable `.snap` bundle here (relative to the project root). Keep it outside `build.outDir`. */
  output?: string
  /** Write the `.snap.json` descriptor here. Keep it outside `build.outDir`. */
  descriptor?: string
  /** Informational runtime requirements recorded in the descriptor. */
  runtime?: Record<string, string>
  /** Where to push: a local directory, `ssh://host/path`, or a bucket (`s3://`, `gs://`, `azure://`). */
  push?: string
  /** Activate the pushed release atomically (release roots only). */
  activate?: boolean
  /** Called with the pack result. */
  onSnapshot?: (result: PackResult) => void | Promise<void>
}

export default function websnap(options?: WebSnapViteOptions): Plugin
