import type { PackResult } from '@websnap/core'

export interface WebSnapWebpackOptions {
  /**
   * Snapshot this build. By default only production-mode builds are
   * snapshotted, and `WEBSNAP_DISABLE=1` turns the plugin off.
   */
  enabled?: boolean
  /** Also snapshot rebuilds in watch mode. */
  watch?: boolean
  /** Content store directory. Defaults to `$WEBSNAP_STORE`, then the per-user cache directory. */
  store?: string
  /** Reference name for the new snapshot. */
  name?: string
  exclude?: string[]
  include?: string[]
  /** Secret key file to sign the snapshot with. */
  signingKey?: string
  /** Write a portable `.snap` bundle here (relative to the compiler context). Keep it outside `output.path`. */
  output?: string
  /** Write the `.snap.json` descriptor here. Keep it outside `output.path`. */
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

/** webpack 5 and Rspack plugin. */
declare class WebSnapPlugin {
  constructor(options?: WebSnapWebpackOptions)
  apply(compiler: unknown): void
}

export { WebSnapPlugin }
export default WebSnapPlugin
