package websnap

import (
	"context"
	"strconv"
	"strings"
	"time"
)

// TrustOptions is the trust policy for operations that accept content.
type TrustOptions struct {
	// TrustedKeys are Ed25519 public keys ("ed25519:<hex>") or files holding
	// one.
	TrustedKeys []string
	// RequireSignature fails unless the snapshot is signed by a trusted key.
	RequireSignature bool
	// RequireRelease fails unless a bucket reference carries a release
	// statement signed by a trusted key. A channel once seen with one
	// requires it from then on regardless.
	RequireRelease bool
	// AllowDowngrade accepts a release older than one already accepted
	// from the same channel.
	AllowDowngrade bool
	// TrustRoot is a pinned trust root file (see websnap root). Its release
	// keys and threshold decide, and rotations the bucket publishes are
	// followed. Excludes TrustedKeys.
	TrustRoot string
	// Threshold is the number of distinct trusted keys that must sign.
	Threshold int
	// MaxAge refuses a release statement issued longer ago than this.
	MaxAge time.Duration
	// StateDir keeps accepted-release and root state outside the store.
	StateDir string
}

func (t *TrustOptions) args() []string {
	if t == nil {
		return nil
	}
	var a []string
	for _, k := range t.TrustedKeys {
		a = append(a, "--trusted-key="+k)
	}
	if t.RequireSignature {
		a = append(a, "--require-signature")
	}
	if t.RequireRelease {
		a = append(a, "--require-release")
	}
	if t.AllowDowngrade {
		a = append(a, "--allow-downgrade")
	}
	a = appendOpt(a, "--trust-root", t.TrustRoot)
	if t.Threshold > 0 {
		a = append(a, "--threshold="+strconv.Itoa(t.Threshold))
	}
	if t.MaxAge > 0 {
		a = append(a, "--max-age="+strconv.FormatInt(int64((t.MaxAge+time.Second-1)/time.Second), 10)+"s")
	}
	a = appendOpt(a, "--state-dir", t.StateDir)
	return a
}

// PackOptions configures Pack.
type PackOptions struct {
	// Name points a reference at the new snapshot.
	Name string
	// Exclude and Include are globs; Include overrides exclusions, the
	// defaults (.git, .env*, private keys, ...) included.
	Exclude, Include []string
	// NoDefaultExcludes turns the default exclusions off.
	NoDefaultExcludes bool
	// SigningKey is a secret key file to sign the snapshot with.
	SigningKey string
	// Output also writes a portable .snap bundle; Descriptor also writes the
	// .snap.json reference descriptor.
	Output, Descriptor string
}

// Pack creates a snapshot of dir in the store.
func (c *Client) Pack(ctx context.Context, dir string, o *PackOptions) (*PackResult, error) {
	a := []string{"pack"}
	if o != nil {
		a = appendOpt(a, "--name", o.Name)
		for _, g := range o.Exclude {
			a = append(a, "--exclude="+g)
		}
		for _, g := range o.Include {
			a = append(a, "--include="+g)
		}
		if o.NoDefaultExcludes {
			a = append(a, "--no-default-excludes")
		}
		a = appendOpt(a, "--sign", o.SigningKey)
		a = appendOpt(a, "--output", o.Output)
		a = appendOpt(a, "--descriptor", o.Descriptor)
	}
	var r PackResult
	return &r, c.run(ctx, &r, a, dir)
}

// Inspect describes a retained snapshot: a reference, an identity or a
// unique identity prefix, or a .snap, .snap.delta or .snap.json file. With
// files, every entry is listed.
func (c *Client) Inspect(ctx context.Context, snapshot string, files bool) (*InspectResult, error) {
	a := []string{"inspect"}
	if files {
		a = append(a, "--files")
	}
	var r InspectResult
	return &r, c.run(ctx, &r, a, snapshot)
}

// Verify re-hashes every object of a snapshot and applies the trust policy.
func (c *Client) Verify(ctx context.Context, snapshot string, t *TrustOptions) (*VerifyResult, error) {
	var r VerifyResult
	return &r, c.run(ctx, &r, append([]string{"verify"}, t.args()...), snapshot)
}

// RestoreOptions configures Restore.
type RestoreOptions struct {
	TrustOptions
	// Replace swaps an existing output directory atomically.
	Replace bool
}

// Restore reconstructs a snapshot into output, atomically.
func (c *Client) Restore(ctx context.Context, snapshot, output string, o *RestoreOptions) (*RestoreResult, error) {
	a := []string{"restore", "--output=" + output}
	if o != nil {
		if o.Replace {
			a = append(a, "--replace")
		}
		a = append(a, o.TrustOptions.args()...)
	}
	var r RestoreResult
	return &r, c.run(ctx, &r, a, snapshot)
}

// Diff compares two snapshots.
func (c *Client) Diff(ctx context.Context, old, new string) (*DiffResult, error) {
	var r DiffResult
	return &r, c.run(ctx, &r, []string{"diff"}, old, new)
}

// Export writes a portable .snap bundle, or a .snap.delta without the
// content of bases.
func (c *Client) Export(ctx context.Context, snapshot, output string, bases ...string) (*ExportResult, error) {
	a := []string{"export", "--output=" + output}
	for _, b := range bases {
		a = append(a, "--base="+b)
	}
	var r ExportResult
	return &r, c.run(ctx, &r, a, snapshot)
}

// Import imports a .snap or .snap.delta bundle, verifying every object.
func (c *Client) Import(ctx context.Context, file string, t *TrustOptions) (*ImportResult, error) {
	var r ImportResult
	return &r, c.run(ctx, &r, append([]string{"import"}, t.args()...), file)
}

// PushOptions configures Push.
type PushOptions struct {
	// Activate makes the snapshot the release root's current release,
	// atomically. Release roots only.
	Activate bool
	// Name is the reference to set at the destination. Default: the
	// snapshot argument, when it is a reference name.
	Name string
	// SigningKey is a secret key file to sign a bucket reference's release
	// statement with.
	SigningKey string
	// SigningKeys add further signatures, for receivers that require a
	// threshold.
	SigningKeys []string
	// Expires makes receivers refuse the release after this long (whole
	// seconds; publish again to extend it). Buckets only.
	Expires time.Duration
	// Platforms the release is for, as <os>-<arch> (linux-x86_64,
	// macos-aarch64, windows-x86_64). Buckets only.
	Platforms []string
	// MinReceiver is the oldest WebSnap version (MAJOR.MINOR.PATCH) able to
	// install the release. Buckets only.
	MinReceiver string
	// AllowHTTP permits a plain http:// object storage endpoint. Local
	// development only.
	AllowHTTP bool
}

// Push sends a snapshot to a release root (a directory or
// ssh://[user@]host[:port]/path) or a bucket (s3://, gs://, azure://),
// transferring only missing content. Bucket credentials come from the
// environment; see Client.Env.
func (c *Client) Push(ctx context.Context, snapshot, destination string, o *PushOptions) (*TransferResult, error) {
	a := []string{"push"}
	if o != nil {
		if o.Activate {
			a = append(a, "--activate")
		}
		a = appendOpt(a, "--name", o.Name)
		a = appendOpt(a, "--sign", o.SigningKey)
		for _, k := range o.SigningKeys {
			a = append(a, "--sign="+k)
		}
		if o.Expires > 0 {
			a = append(a, "--expires="+strconv.FormatInt(int64((o.Expires+time.Second-1)/time.Second), 10)+"s")
		}
		for _, p := range o.Platforms {
			a = append(a, "--platform="+p)
		}
		a = appendOpt(a, "--min-receiver", o.MinReceiver)
		if o.AllowHTTP {
			a = append(a, "--allow-http")
		}
	}
	var r TransferResult
	return &r, c.run(ctx, &r, a, snapshot, destination)
}

// DeployOptions configures Deploy.
type DeployOptions struct {
	// Preview creates a preview deployment instead of a production one.
	Preview bool
	// Branch names the branch on Netlify and Cloudflare Pages.
	Branch string
	// AllowHTTP permits a plain http:// API URL. Local development only.
	AllowHTTP bool
}

// Deploy publishes a snapshot to Netlify (netlify://SITE), Vercel
// (vercel://PROJECT or vercel://TEAM/PROJECT) or Cloudflare Pages
// (cloudflare-pages://ACCOUNT_ID/PROJECT), uploading only the files the
// platform lacks, and waits for the deployment to go live. The API token
// comes from NETLIFY_AUTH_TOKEN, VERCEL_TOKEN or CLOUDFLARE_API_TOKEN in the
// environment; see Client.Env.
func (c *Client) Deploy(ctx context.Context, snapshot, destination string, o *DeployOptions) (*DeploymentResult, error) {
	if !isHosting(destination) {
		return nil, &Error{Kind: "invalid_input", Message: destination + ": expected netlify://, vercel:// or cloudflare-pages://"}
	}
	a := []string{"push"}
	if o != nil {
		if o.Preview {
			a = append(a, "--preview")
		}
		a = appendOpt(a, "--branch", o.Branch)
		if o.AllowHTTP {
			a = append(a, "--allow-http")
		}
	}
	var r DeploymentResult
	return &r, c.run(ctx, &r, a, snapshot, destination)
}

func isHosting(destination string) bool {
	for _, s := range []string{"netlify://", "vercel://", "cloudflare-pages://"} {
		if strings.HasPrefix(destination, s) {
			return true
		}
	}
	return false
}

// PullOptions configures Pull.
type PullOptions struct {
	TrustOptions
	// Peers are servers started with websnap share to fetch content-addressed
	// objects from before the bucket; what they return is verified. Buckets
	// and descriptor URLs only.
	Peers []string
	// AllowHTTP permits plain http:// sources. Local development only.
	AllowHTTP bool
}

// Pull fetches a snapshot into the store from a bucket (snapshot names the
// reference or identity), a descriptor URL (https://.../refs/NAME.snap.json),
// a published bundle (https://.../app.snap) or a release root (a directory or
// ssh://). snapshot may be empty for URLs.
func (c *Client) Pull(ctx context.Context, source, snapshot string, o *PullOptions) (*TransferResult, error) {
	a := []string{"pull"}
	if o != nil {
		a = append(a, o.TrustOptions.args()...)
		for _, p := range o.Peers {
			a = append(a, "--peer="+p)
		}
		if o.AllowHTTP {
			a = append(a, "--allow-http")
		}
	}
	var r TransferResult
	return &r, c.run(ctx, &r, a, positional(source, snapshot)...)
}

// SyncOptions configures Sync.
type SyncOptions struct {
	TrustOptions
	// Peers are servers started with websnap share to fetch content-addressed
	// objects from before the bucket; what they return is verified. Buckets
	// and descriptor URLs only.
	Peers []string
	// KeepReleases is how many release directories to keep, the current one
	// included. Default 3.
	KeepReleases int
	// DryRun only reads the descriptor and reports whether the release root
	// would change.
	DryRun bool
	// Hooks is a hooks file of commands to run before and after each
	// activation (see the README). A failed hook gives an ErrHook error.
	Hooks string
	// RetryQuarantined tries again a release whose activation hooks failed;
	// it is otherwise skipped until the reference names another release.
	RetryQuarantined bool
	// AllowHTTP permits plain http:// endpoints. Local development only.
	AllowHTTP bool
}

func (o *SyncOptions) args() []string {
	if o == nil {
		return nil
	}
	a := o.TrustOptions.args()
	if o.KeepReleases > 0 {
		a = append(a, "--keep-releases="+strconv.Itoa(o.KeepReleases))
	}
	if o.AllowHTTP {
		a = append(a, "--allow-http")
	}
	if o.Hooks != "" {
		a = append(a, "--hooks="+o.Hooks)
	}
	if o.RetryQuarantined {
		a = append(a, "--retry-quarantined")
	}
	for _, p := range o.Peers {
		a = append(a, "--peer="+p)
	}
	return a
}

// Sync brings the release root root to the snapshot a bucket reference (or
// descriptor URL) names: it fetches only missing objects into <root>/store,
// verifies them, activates the snapshot atomically and collects content no
// kept release needs. It does nothing when the snapshot is already current.
func (c *Client) Sync(ctx context.Context, source, snapshot, root string, o *SyncOptions) (*SyncResult, error) {
	a := append([]string{"sync", "--root=" + root}, o.args()...)
	if o != nil && o.DryRun {
		a = append(a, "--dry-run")
	}
	var r SyncResult
	return &r, c.run(ctx, &r, a, positional(source, snapshot)...)
}

// DistributeOptions configures Distribute.
type DistributeOptions struct {
	// Origin is a bucket to publish the snapshot to and have nodes sync
	// from. Without it, this machine serves the snapshot as the fleet's
	// [origin] node with Credentials until every node is done.
	Origin string
	// Credentials is this machine's mesh credentials directory (ca.pem,
	// node.pem, node.key), as the [origin] node.
	Credentials string
	// Listen is the address to serve on as the [origin] node. Default: its
	// address in the fleet file.
	Listen string
	// Direct has every node sync from the source alone, without the mesh.
	Direct bool
	// Parallel is the number of nodes updated at once. Default: the fleet
	// file's.
	Parallel int
	// AllowHTTP permits a plain http:// bucket. Local development only.
	AllowHTTP bool
}

func (o *DistributeOptions) args() []string {
	if o == nil {
		return nil
	}
	var a []string
	if o.Origin != "" {
		a = append(a, "--origin="+o.Origin)
	}
	if o.Credentials != "" {
		a = append(a, "--credentials="+o.Credentials)
	}
	if o.Listen != "" {
		a = append(a, "--listen="+o.Listen)
	}
	if o.Direct {
		a = append(a, "--direct")
	}
	if o.Parallel > 0 {
		a = append(a, "--parallel="+strconv.Itoa(o.Parallel))
	}
	if o.AllowHTTP {
		a = append(a, "--allow-http")
	}
	return a
}

// Distribute updates every node of the fleet file to snapshot from the
// store, running `websnap sync` on each node over SSH, through the mesh
// unless o.Direct. It returns the report also when nodes failed: check
// Failed and each NodeResults entry.
func (c *Client) Distribute(ctx context.Context, snapshot, fleet string, o *DistributeOptions) (*DistributeResult, error) {
	a := append([]string{"distribute", "--fleet=" + fleet}, o.args()...)
	var r DistributeResult
	if err := c.exec(ctx, &r, true, a, snapshot); err != nil {
		return nil, err
	}
	return &r, nil
}

// Follow keeps root at the snapshot the reference names, checking every
// interval, until ctx is cancelled. Each change is passed to onChange; a
// failed check leaves the current release serving and is retried at the
// next interval. Follow returns nil when ctx is cancelled.
func (c *Client) Follow(ctx context.Context, source, snapshot, root string, every time.Duration, o *SyncOptions, onChange func(*SyncResult)) error {
	if o != nil && o.DryRun {
		return &Error{Kind: "invalid_input", Message: "Follow does not take DryRun"}
	}
	for {
		r, err := c.Sync(ctx, source, snapshot, root, o)
		if ctx.Err() != nil {
			return nil
		}
		if err == nil && r.Changed && onChange != nil {
			onChange(r)
		} else if err != nil && c.Log != nil {
			c.Log(err.Error())
		}
		select {
		case <-ctx.Done():
			return nil
		case <-time.After(every):
		}
	}
}

// Current returns the active release of a local release root, or nil before
// the first activation. On Windows `current` is a pointer file rather than a
// symbolic link; Dir is the directory to load on every platform.
func (c *Client) Current(ctx context.Context, root string) (*CurrentRelease, error) {
	var r *CurrentRelease
	return r, c.run(ctx, &r, []string{"current", "--root=" + root})
}

// RollbackOptions configures Rollback. A nil *RollbackOptions uses the
// defaults.
type RollbackOptions struct {
	// KeepReleases is how many release directories to keep, the current one
	// included. Default 3.
	KeepReleases int
	// Hooks is a hooks file, as for SyncOptions.
	Hooks string
}

// Rollback makes a retained snapshot the current release of a local release
// root; with an empty snapshot, the previously active one.
func (c *Client) Rollback(ctx context.Context, root, snapshot string, o *RollbackOptions) (*ActivateResult, error) {
	a := []string{"rollback", "--root=" + root}
	if o != nil && o.KeepReleases > 0 {
		a = append(a, "--keep-releases="+strconv.Itoa(o.KeepReleases))
	}
	if o != nil && o.Hooks != "" {
		a = append(a, "--hooks="+o.Hooks)
	}
	var r ActivateResult
	return &r, c.run(ctx, &r, a, positional(snapshot)...)
}

// Tag points the reference name at a snapshot.
func (c *Client) Tag(ctx context.Context, name, snapshot string) error {
	return c.run(ctx, nil, []string{"tag"}, name, snapshot)
}

// Pin keeps a snapshot from garbage collection; Unpin undoes it.
func (c *Client) Pin(ctx context.Context, snapshot string) error {
	return c.run(ctx, nil, []string{"pin"}, snapshot)
}

// Unpin lets garbage collection consider a pinned snapshot again.
func (c *Client) Unpin(ctx context.Context, snapshot string) error {
	return c.run(ctx, nil, []string{"unpin"}, snapshot)
}

// Remove stops retaining a snapshot; GC reclaims its content.
func (c *Client) Remove(ctx context.Context, snapshot string) error {
	return c.run(ctx, nil, []string{"remove"}, snapshot)
}

// Sign adds a signature by the secret key in keyFile to a snapshot.
func (c *Client) Sign(ctx context.Context, snapshot, keyFile string) (*Signature, error) {
	var r Signature
	return &r, c.run(ctx, &r, []string{"sign", "--key=" + keyFile}, snapshot)
}

// History lists the store's events and references.
func (c *Client) History(ctx context.Context) (*HistoryResult, error) {
	var r HistoryResult
	return &r, c.run(ctx, &r, []string{"history"})
}

// GCOptions configures GC.
type GCOptions struct {
	DryRun bool
	// KeepLast first drops all but the N most recent unpinned, untagged
	// snapshots.
	KeepLast int
	// Wait for running operations instead of failing with ErrConflict.
	Wait bool
}

// GC removes content no retained snapshot references.
func (c *Client) GC(ctx context.Context, o *GCOptions) (*GcResult, error) {
	a := []string{"gc"}
	if o != nil {
		if o.DryRun {
			a = append(a, "--dry-run")
		}
		if o.KeepLast > 0 {
			a = append(a, "--keep-last="+strconv.Itoa(o.KeepLast))
		}
		if o.Wait {
			a = append(a, "--wait")
		}
	}
	var r GcResult
	return &r, c.run(ctx, &r, a)
}

// GenerateKey writes a new Ed25519 secret key to output, readable only by
// its owner. It never overwrites a file.
func (c *Client) GenerateKey(ctx context.Context, output string) (*KeyResult, error) {
	var r KeyResult
	return &r, c.run(ctx, &r, []string{"key", "generate", "--output=" + output})
}

// PublicKey returns the public key of a secret key file.
func (c *Client) PublicKey(ctx context.Context, keyFile string) (*KeyResult, error) {
	var r KeyResult
	return &r, c.run(ctx, &r, []string{"key", "public"}, keyFile)
}

// Version returns the websnap binary's version, such as "0.1.0".
func (c *Client) Version(ctx context.Context) (string, error) {
	bin := c.Binary
	if bin == "" {
		bin = "websnap"
	}
	out, err := execOutput(ctx, bin, "--version")
	if err != nil {
		return "", err
	}
	f := splitFields(out)
	if len(f) < 2 {
		return "", &Error{Kind: "protocol", Message: "unexpected version output: " + out}
	}
	return f[1], nil
}

func appendOpt(a []string, flag, v string) []string {
	if v == "" {
		return a
	}
	return append(a, flag+"="+v)
}

// positional drops trailing empty optional arguments.
func positional(args ...string) []string {
	for len(args) > 0 && args[len(args)-1] == "" {
		args = args[:len(args)-1]
	}
	return args
}
