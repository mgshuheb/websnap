export interface UpdaterOptions {
  /**
   * The channel: a descriptor URL (`https://updates.example.com/app/refs/stable.snap.json`)
   * or a bucket (`s3://`, `gs://`, `azure://`, `file://`) with `reference`.
   */
  source: string
  /** Reference name when `source` is a bucket, for example `stable`. */
  reference?: string
  /** Release root in the app's data directory, for example `path.join(app.getPath('userData'), 'updates')`. */
  root: string
  /** Public keys (`ed25519:<hex>`) releases must be signed with. This or `trustRoot` is required. */
  trustedKeys?: string[]
  /** A pinned trust root file (`root.json`) instead of `trustedKeys`; rotations in the bucket are followed. */
  trustRoot?: string
  /**
   * Refuse a channel whose descriptor carries no release statement signed by a trusted key, which is
   * what guards against rollback and freeze. A channel once seen with one requires it from then on regardless.
   */
  requireRelease?: boolean
  /** Distinct trusted keys that must sign (default 1). */
  threshold?: number
  /** Refuse a release statement issued more than this many seconds ago. */
  maxAge?: number
  /** Where accepted-release state is kept (default `$WEBSNAP_STATE_DIR`, else beside the store). */
  stateDir?: string
  /** Release directories to keep, the current one included. Default 2. */
  keepReleases?: number
  /** Permit plain `http://`. Local development only. */
  allowHttp?: boolean
}

export interface CurrentRelease {
  snapshot: string
  /** The release directory. */
  dir: string
  previous: string | null
}

export interface UpdateResult {
  /** Whether a new release was installed. */
  changed: boolean
  /** The release the channel names (or, once one was installed, that one). */
  snapshot: string
  /** True when the installed release differs from the one this process loaded. */
  restartRequired: boolean
  /** Bytes downloaded. */
  fetchedBytes?: number
}

export interface Updater {
  /** The active release, or `null` before the first update. */
  current(): Promise<CurrentRelease | null>
  /**
   * The directory to load content from: the active release, or `fallback`
   * (the content shipped with the app) before the first update. Call it once
   * at startup and keep using the result for the life of the process.
   */
  contentDir(fallback: string): Promise<string>
  /** Whether the channel names a release other than the active one. Reads only the signed descriptor. */
  check(): Promise<{ available: boolean; snapshot: string }>
  /**
   * Downloads only what is missing, verifies it, and activates it for the
   * next start. At most one release is activated per process; later calls
   * return `restartRequired` without downloading.
   */
  update(options?: {
    onProgress?: (event: import('@websnap/core').ProgressEvent) => void
    signal?: AbortSignal
  }): Promise<UpdateResult>
  /** Activates the previous release again. */
  rollback(): Promise<import('@websnap/core').ActivateResult>
}

export declare function createUpdater(options: UpdaterOptions): Updater

/** Maps a request path to a file inside `dir`, or `null` when it names no file or would leave `dir`. */
export declare function resolveAsset(dir: string, urlPath: string): string | null

/** A handler for `protocol.handle(scheme, handler)` that serves the directory `dir()` names. */
export declare function createAssetHandler(options: {
  dir: () => string
  net: { fetch(url: string): Promise<Response> }
}): (request: Request) => Promise<Response>
