/** Content identity, `b3:` followed by 64 hex digits. */
export type Id = string

export interface ProgressEvent {
  phase: 'pack' | 'restore' | 'send' | 'receive' | 'import' | 'distribute'
  /** Logical content bytes processed in this phase; in `distribute`, nodes updated or out of attempts. */
  done: number
  /** Logical content bytes this phase will process; in `distribute`, the fleet's nodes. */
  total: number
}

export interface StoreOptions {
  /** Content store directory. Defaults to `$WEBSNAP_STORE`, then the per-user cache directory. */
  store?: string
  /** Sync data to disk before publishing snapshots (default `true`). */
  fsync?: boolean
  /** Called with progress at most every 100 ms and at phase boundaries. */
  onProgress?: (event: ProgressEvent) => void
  /**
   * Cancels the operation. It stops at the next file or object boundary and
   * rejects with code `WEBSNAP_CANCELLED`; stores and outputs keep their previous state.
   */
  signal?: AbortSignal
}

export interface TrustOptions {
  /** Trusted Ed25519 public keys (`ed25519:<hex>`) or files containing one. Naming any key requires a trusted signature. */
  trustedKeys?: string[]
  /** Fail unless signed by a trusted key. */
  requireSignature?: boolean
  /**
   * Fail unless a bucket reference carries a release statement signed by a trusted key.
   * A channel once seen with one requires it from then on regardless.
   */
  requireRelease?: boolean
  /** Accept a release older than one already accepted from the same channel (an intended downgrade). */
  allowDowngrade?: boolean
  /** Distinct trusted keys that must sign (default 1). */
  threshold?: number
  /**
   * Pinned trust root file (`root.json`, see `websnap root`). Its release keys and threshold decide,
   * and rotations published in the bucket are followed. Excludes `trustedKeys`.
   */
  trustRoot?: string
  /** Refuse a release statement issued more than this many seconds ago. */
  maxAge?: number
  /** Keep accepted-release and root state here instead of in the store (default `$WEBSNAP_STATE_DIR`). */
  stateDir?: string
}

export interface PackOptions extends StoreOptions {
  /** Reference name to point at the new snapshot. */
  name?: string
  /** Glob patterns to exclude. */
  exclude?: string[]
  /** Patterns that override exclusions, including the defaults. */
  include?: string[]
  /** Apply the default exclusions (`.git`, `.env*`, `node_modules/.cache`, ...). Default `true`. */
  defaultExcludes?: boolean
  /** Secret key file to sign the snapshot with. */
  signingKey?: string
  /** Also write a portable `.snap` bundle to this path. */
  output?: string
  /** Also write the `.snap.json` reference descriptor to this path. */
  descriptor?: string
  /** Informational runtime requirements recorded in the descriptor, e.g. `{ node: ">=20" }`. */
  runtime?: Record<string, string>
}

export interface PackResult {
  snapshot: Id
  manifest: Id
  files: number
  dirs: number
  symlinks: number
  bytes: number
  blobs: number
  newBlobs: number
  storedBytes: number
  reusedBytes: number
  excluded: string[]
  /** Paths that look like they contain private keys. Review these before distributing. */
  suspicious: string[]
  elapsedMs: number
}

export interface Signature {
  key: string
  sig: string
}

export interface Descriptor {
  format: string
  snapshot: Id
  manifest: Id
  size: number
  files: number
  requires?: string[]
  /** Informational runtime requirements, e.g. `{ node: ">=20" }`. Never executed. */
  runtime?: Record<string, string>
  signatures?: Signature[]
  /** On bucket references: the publisher's statement binding the snapshot to the channel. */
  release?: ReleaseStatement
}

export interface ReleaseStatement {
  channel: string
  /** Grows with every publication to the channel. */
  sequence: number
  /** Seconds since the Unix epoch. */
  issued: number
  expires?: number
  platforms?: string[]
  minReceiver?: string
  signatures?: Signature[]
}

export interface InspectResult {
  descriptor: Descriptor
  stats: { files: number; dirs: number; symlinks: number; bytes: number }
  profile: string
}

export type Authenticity = 'unsigned' | 'signed_untrusted' | { trusted: { key: string } }

export interface VerifyResult {
  snapshot: Id
  objectsChecked: number
  integrity: 'passed'
  authenticity: Authenticity
}

export interface RestoreOptions extends StoreOptions, TrustOptions {
  /** Replace an existing output directory atomically. */
  replace?: boolean
}

export interface RestoreResult {
  snapshot: Id
  files: number
  bytes: number
  elapsedMs: number
  authenticity: Authenticity
}

export interface PathChange {
  path: string
  change: 'added' | 'removed' | 'modified' | 'metadata'
}

export interface DiffResult {
  changes: PathChange[]
  newBytes: number
  newBlobs: number
  sharedBytes: number
}

export interface ExportOptions extends StoreOptions {
  /** Snapshots the consumer already has; their content is omitted, producing a `.snap.delta`. */
  bases?: string[]
}

export interface ExportResult {
  snapshot: Id
  bytes: number
  objects: number
  omittedObjects: number
  /** Bytes of the manifest as written: a delta against a base when `manifestDelta`. */
  manifestBytes: number
  manifestDelta: boolean
  complete: boolean
}

export interface ImportResult {
  snapshot: Id
  objects: number
  storedBytes: number
  fetchedBytes: number
  importedBytes: number
}

export interface PushOptions extends StoreOptions {
  /** Atomically make the snapshot the destination's current release. */
  activate?: boolean
  /** Reference name to set on the destination. Defaults to `snapshot` when that is a reference name. */
  name?: string
  /** Buckets: secret key file(s) to sign the reference's release statement with, one signature each. */
  signingKey?: string | string[]
  /** Buckets: seconds after which receivers refuse the release; publish again to extend it. */
  expiresIn?: number
  /** Buckets: platforms the release is for, as `<os>-<arch>` (`linux-x86_64`, `macos-aarch64`, `windows-x86_64`). */
  platforms?: string[]
  /** Buckets: oldest WebSnap receiver version (`MAJOR.MINOR.PATCH`) able to install the release. */
  minReceiver?: string
  /**
   * Retry transient transport failures (default `true`): each request a few
   * times, then the whole operation. A pull keeps what already arrived. A
   * hosting deploy is not repeated once the platform may have created it.
   */
  retry?: boolean
  /** Permit a plain `http://` object storage endpoint. Local development only. */
  allowHttp?: boolean
}

export interface DeployOptions extends StoreOptions {
  /** Create a preview (Netlify draft, Vercel preview, Cloudflare Pages preview branch) instead of a production deployment. */
  preview?: boolean
  /** Branch name for Netlify and Cloudflare Pages deployments. */
  branch?: string
  /** Retry transient failures (default `true`). */
  retry?: boolean
  /** Permit a plain `http://` API URL (`WEBSNAP_*_API_URL`). Local development only. */
  allowHttp?: boolean
}

export interface DeploymentResult {
  snapshot: Id
  platform: 'netlify' | 'vercel' | 'cloudflare-pages'
  /** The platform's deployment identifier. */
  deployment: string
  /** Where the deployment is served, when the platform reports it. */
  url: string | null
  preview: boolean
  files: number
  /** Files the platform lacked and that were uploaded. */
  uploadedFiles: number
  uploadedBytes: number
  /** Bytes of files the platform already held. */
  reusedBytes: number
  elapsedMs: number
}

export interface PullOptions extends StoreOptions, TrustOptions {
  /**
   * Buckets: peers (`websnap share`, e.g. `http://10.0.0.5:8417`) to fetch content-addressed
   * objects from before the bucket. What they return is verified; plain HTTP is accepted on the LAN.
   */
  peers?: string[]
  /** Permit plain `http://` sources. Default `false`. */
  allowHttp?: boolean
  /** Retry transient transport failures (default `true`); what already arrived is kept. */
  retry?: boolean
}

export interface DistributeOptions extends StoreOptions {
  /**
   * A bucket to publish the snapshot to and have nodes sync from. Without
   * it, this machine serves the snapshot as the fleet's `[origin]` node,
   * with `credentials`, until every node is done.
   */
  origin?: string
  /** This machine's mesh credentials directory (ca.pem, node.pem, node.key), as the `[origin]` node. */
  credentials?: string
  /** Address to serve on as the `[origin]` node. Default: its address in the fleet file. */
  listen?: string
  /** Every node syncs from the source alone, without the mesh. */
  direct?: boolean
  /** Nodes updated at once. Default: the fleet file's `parallel`. */
  parallel?: number
  /** Allow a plain `http://` bucket (local development only). */
  allowHttp?: boolean
}

export interface DistributeNodeResult {
  name: string
  region?: string | null
  /** `seed`, `peer` or `direct`. */
  role: string
  ok: boolean
  error?: string | null
  attempts: number
  /** The last attempt's time. */
  elapsedMs: number
  changed: boolean
  /**
   * Bytes the node received from the source (bucket or origin node). Byte
   * counts are the last attempt's: what a failed attempt received counts as
   * reused by the next.
   */
  originBytes: number
  /** Bytes the node received from other nodes. */
  peerBytes: number
  /** Of `peerBytes`, those from nodes in another region. */
  crossRegionBytes: number
  reusedBytes: number
  reassigned: number
  verificationFailures: number
}

export interface DistributeResult {
  snapshot: string
  fleet: string
  mesh: boolean
  nodes: number
  completed: number
  failed: number
  seeds: string[]
  originBytes: number
  peerBytes: number
  crossRegionBytes: number
  reusedBytes: number
  reassigned: number
  verificationFailures: number
  elapsedMs: number
  nodeResults: DistributeNodeResult[]
}

export interface TransferResult {
  snapshot: Id
  artifactBytes: number
  reusedBytes: number
  missingBytes: number
  objectsSent: number
  payloadBytes: number
  manifestBytes: number
  protocolBytes: number
  upToDate: boolean
  activated: boolean
  /** With activation, the release that was current before it (equal to `snapshot` when nothing changed). */
  previous: Id | null
  elapsedMs: number
}

export interface SyncOptions extends StoreOptions, TrustOptions {
  /**
   * Buckets: peers (`websnap share`, e.g. `http://10.0.0.5:8417`) to fetch content-addressed
   * objects from before the bucket. What they return is verified; plain HTTP is accepted on the LAN.
   */
  peers?: string[]
  /** Release directories to keep, the current one included. Default 3. */
  keepReleases?: number
  /** Report whether the release root would change, reading only the descriptor. */
  dryRun?: boolean
  /**
   * Hooks file: commands this server runs before and after each activation
   * (see the README). Read from this machine, never from the snapshot.
   */
  hooks?: string
  /**
   * Try again a release whose activation hooks failed. Such a release is
   * otherwise quarantined: skipped until the reference names another release.
   */
  retryQuarantined?: boolean
  /** Permit plain `http://` endpoints. Default `false`. */
  allowHttp?: boolean
  /** Retry transient transport failures (default `true`). */
  retry?: boolean
}

export interface SyncResult {
  /** The snapshot the reference names. */
  snapshot: Id
  /** Whether the release root changed (or, with `dryRun`, would change). */
  changed: boolean
  /** The transfer, when content was fetched. Absent with `dryRun`. */
  fetched?: TransferResult | null
  /** The activation, when the release changed. Absent with `dryRun`. */
  activated?: ActivateResult | null
  dryRun?: true
}

export interface KeyResult {
  /** `ed25519:<hex>`, to list in `trustedKeys`. */
  publicKey: string
  secretKeyFile?: string
}

export interface ActivateResult {
  snapshot: Id
  previous: Id | null
  /** False when an existing, verified release directory was activated. */
  materialized: boolean
  /** The older release directory patched into this one, if any. */
  recycled: Id | null
  /** File bytes written to build the release directory. */
  writtenBytes: number
  /** Release directories removed to honor the retention limit. */
  removed: Id[]
  elapsedMs: number
}

export interface CurrentRelease {
  snapshot: Id
  /** The release directory. */
  dir: string
  /** The release `current` replaced, if any. */
  previous: Id | null
}

export interface RollbackOptions extends StoreOptions {
  /** Release directories to keep, the current one included. Default 3. */
  keepReleases?: number
  /**
   * Hooks file: commands this server runs before and after each activation
   * (see the README). Read from this machine, never from the snapshot.
   */
  hooks?: string
}

export interface HistoryResult {
  /** `time` is seconds since the Unix epoch. */
  history: { time: number; event: string; snapshot: Id }[]
  refs: { name: string; snapshot: Id }[]
}

export interface GcOptions extends StoreOptions {
  dryRun?: boolean
  /** Retain only the most recent N unpinned snapshots before collecting. */
  keepLast?: number
}

export interface GcResult {
  snapshotsRemoved: number
  objectsRemoved: number
  bytesRemoved: number
  manifestsRemoved: number
  objectsRetained: number
  tempFilesRemoved: number
}

/** Error raised by every operation. `code` is stable across releases. */
export declare class WebSnapError extends Error {
  code:
    | 'WEBSNAP_IO'
    | 'WEBSNAP_INVALID_INPUT'
    | 'WEBSNAP_NOT_FOUND'
    | 'WEBSNAP_INTEGRITY'
    | 'WEBSNAP_LIMIT'
    | 'WEBSNAP_UNSUPPORTED'
    | 'WEBSNAP_AUTHENTICATION'
    | 'WEBSNAP_PROTOCOL'
    | 'WEBSNAP_TRANSPORT'
    | 'WEBSNAP_CONFLICT'
    | 'WEBSNAP_CANCELLED'
    | 'WEBSNAP_HOOK'
}

/** Creates a snapshot of a directory. */
export declare function pack(dir: string, options?: PackOptions): Promise<PackResult>
/** Describes a retained snapshot. `snapshot` is a reference name, identity or unique prefix. */
export declare function inspect(snapshot: string, options?: StoreOptions): Promise<InspectResult>
/** Verifies every object of a retained snapshot and applies the trust policy. */
export declare function verify(snapshot: string, options?: StoreOptions & TrustOptions): Promise<VerifyResult>
/** Reconstructs a snapshot into a directory atomically, verifying all content. */
export declare function restore(snapshot: string, output: string, options?: RestoreOptions): Promise<RestoreResult>
/** Compares two retained snapshots. */
export declare function diff(oldSnapshot: string, newSnapshot: string, options?: StoreOptions): Promise<DiffResult>
/** Writes a portable `.snap` bundle, or a `.snap.delta` when `bases` is given. */
export declare function exportBundle(snapshot: string, output: string, options?: ExportOptions): Promise<ExportResult>
/** Imports a `.snap` or `.snap.delta` bundle, verifying every object. */
export declare function importBundle(file: string, options?: StoreOptions & TrustOptions): Promise<ImportResult>
/** Sends a snapshot to a release root (a local directory or `ssh://host/path`) or a bucket (`s3://`, `gs://`, `azure://`, `file://`). */
export declare function push(snapshot: string, destination: string, options?: PushOptions): Promise<TransferResult>
/**
 * Publishes a snapshot to Netlify (`netlify://SITE`), Vercel
 * (`vercel://PROJECT` or `vercel://TEAM/PROJECT`) or Cloudflare Pages
 * (`cloudflare-pages://ACCOUNT_ID/PROJECT`), uploading only the files the
 * platform lacks, and waits for the deployment to go live. The API token
 * comes from `NETLIFY_AUTH_TOKEN`, `VERCEL_TOKEN` or `CLOUDFLARE_API_TOKEN`.
 */
export declare function deploy(snapshot: string, destination: string, options?: DeployOptions): Promise<DeploymentResult>
/** Fetches a snapshot from a release root, a bucket (`s3://`, `gs://`, `azure://`, `file://` with a reference name), a descriptor URL (`https://.../refs/NAME.snap.json`) or a published bundle (`https://.../app.snap`). */
export declare function pull(source: string, snapshot?: string | null, options?: PullOptions): Promise<TransferResult>
/** Brings the release root `root` to the snapshot a bucket reference (or descriptor URL) names, fetching only what it lacks and activating it atomically. */
export declare function sync(source: string, snapshot: string | null | undefined, root: string, options?: SyncOptions): Promise<SyncResult>
/**
 * Updates every node of a fleet file (TOML) to a snapshot from the store,
 * running `websnap sync` on each over SSH (`WEBSNAP_SSH`, `WEBSNAP_REMOTE_COMMAND`).
 * Through the mesh, a few seeds fetch from the source and the other nodes
 * mostly from each other; each node must run `websnap mesh serve`.
 * Resolves to the report also when nodes failed: check `failed`.
 */
export declare function distribute(snapshot: string, fleet: string, options?: DistributeOptions): Promise<DistributeResult>
/** Activates a retained release of a local release root; by default the previous one. */
export declare function rollback(root: string, snapshot?: string | null, options?: RollbackOptions): Promise<ActivateResult>
/**
 * The active release of a local release root, or `null` before the first
 * activation. Load the application or site from `dir`: on Windows, `current`
 * is a pointer file rather than a link.
 */
export declare function current(root: string, options?: StoreOptions): Promise<CurrentRelease | null>
/** Names a retained snapshot. */
export declare function tag(name: string, snapshot: string, options?: StoreOptions): Promise<{ name: string; snapshot: Id }>
/** Lists snapshot history and references. */
export declare function history(options?: StoreOptions): Promise<HistoryResult>
/** Removes content that no retained snapshot references. */
export declare function gc(options?: GcOptions): Promise<GcResult>
/** Library version. */
/** Generates an Ed25519 signing key, written to `output` readable only by its owner. Refuses to overwrite a file. */
export declare function generateKey(output: string): Promise<KeyResult>
/** The public key of a signing key file. */
export declare function publicKey(key: string): Promise<KeyResult>
export declare function version(): string

/** What an adapter reports about a finished build. */
export interface Artifact {
  /** Directory to snapshot. */
  root: string
  include?: string[]
  exclude?: string[]
  /** Informational runtime requirements recorded in the descriptor. Never executed. */
  runtime?: Record<string, string>
}

/**
 * The framework adapter contract. Adapters are passed explicitly; WebSnap
 * never discovers or loads adapter code on its own.
 */
export interface Adapter {
  name: string
  /** Whether the project looks like this framework's output. */
  detect?(projectDir: string): boolean | Promise<boolean>
  /** Locates the finalized artifact. */
  artifact(projectDir: string): Artifact | Promise<Artifact>
  /** Notified after the snapshot is created. */
  packed?(result: PackResult): void | Promise<void>
}

/** Packs the artifact an adapter describes. */
export declare function packArtifact(
  adapter: Adapter,
  projectDir?: string,
  options?: PackOptions & { onArtifact?: (artifact: Artifact, result: PackResult) => void | Promise<void> },
): Promise<PackResult & { artifact: Artifact }>

/**
 * Generic Node.js adapter for an explicitly named build directory that already
 * contains production dependencies. Records `node` (from engines), `entry`
 * (from main or the option) and `platform` as runtime metadata.
 */
export declare function nodeAdapter(options?: { dir?: string; entry?: string }): Adapter
