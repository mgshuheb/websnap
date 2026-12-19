package websnap

import "encoding/json"

// PackResult describes a new snapshot.
type PackResult struct {
	Snapshot    string   `json:"snapshot"`
	Manifest    string   `json:"manifest"`
	Files       uint64   `json:"files"`
	Dirs        uint64   `json:"dirs"`
	Symlinks    uint64   `json:"symlinks"`
	Bytes       uint64   `json:"bytes"`
	Blobs       uint64   `json:"blobs"`
	NewBlobs    uint64   `json:"new_blobs"`
	StoredBytes uint64   `json:"stored_bytes"`
	ReusedBytes uint64   `json:"reused_bytes"`
	Excluded    []string `json:"excluded"`
	// Suspicious lists paths that look like they contain private keys.
	// Review them before distributing the snapshot.
	Suspicious []string `json:"suspicious"`
	ElapsedMs  uint64   `json:"elapsed_ms"`
}

// Signature is an Ed25519 signature over a snapshot identity.
type Signature struct {
	Key string `json:"key"`
	Sig string `json:"sig"`
}

// Descriptor is a snapshot's reference descriptor (.snap.json).
type Descriptor struct {
	Format   string            `json:"format"`
	Snapshot string            `json:"snapshot"`
	Manifest string            `json:"manifest"`
	Size     uint64            `json:"size"`
	Files    uint64            `json:"files"`
	Requires []string          `json:"requires,omitempty"`
	Runtime  map[string]string `json:"runtime,omitempty"`
	// Signatures are checked by Verify, Restore, Pull and Sync against
	// TrustOptions.
	Signatures []Signature `json:"signatures,omitempty"`
	// Release is the publisher's statement binding a bucket reference to
	// its channel; absent elsewhere.
	Release *ReleaseStatement `json:"release,omitempty"`
}

// ReleaseStatement orders the releases of a channel and limits who
// accepts them. Receivers refuse one older than they already accepted.
type ReleaseStatement struct {
	Channel     string      `json:"channel"`
	Sequence    uint64      `json:"sequence"`
	Issued      int64       `json:"issued"`
	Expires     int64       `json:"expires,omitempty"`
	Platforms   []string    `json:"platforms,omitempty"`
	MinReceiver string      `json:"min_receiver,omitempty"`
	Signatures  []Signature `json:"signatures,omitempty"`
}

// Entry is one path of a snapshot, listed by Inspect with Files.
type Entry = json.RawMessage

// InspectResult describes a retained snapshot.
type InspectResult struct {
	Descriptor Descriptor `json:"descriptor"`
	Stats      struct {
		Files    uint64 `json:"files"`
		Dirs     uint64 `json:"dirs"`
		Symlinks uint64 `json:"symlinks"`
		Bytes    uint64 `json:"bytes"`
		BlobRefs uint64 `json:"blob_refs"`
	} `json:"stats"`
	Profile json.Number `json:"profile"`
	Entries []Entry     `json:"entries"`
}

// Authenticity is "unsigned", "signed_untrusted" or, for a signature by a
// trusted key, an object naming the key; see TrustedKey.
type Authenticity json.RawMessage

// MarshalJSON keeps the original form.
func (a Authenticity) MarshalJSON() ([]byte, error) { return json.RawMessage(a).MarshalJSON() }

// UnmarshalJSON keeps the original form.
func (a *Authenticity) UnmarshalJSON(b []byte) error {
	*a = append((*a)[:0], b...)
	return nil
}

// TrustedKey returns the trusted key that signed the snapshot, if any.
func (a Authenticity) TrustedKey() (string, bool) {
	var v struct {
		Trusted *struct {
			Key string `json:"key"`
		} `json:"trusted"`
	}
	if json.Unmarshal(a, &v) != nil || v.Trusted == nil {
		return "", false
	}
	return v.Trusted.Key, true
}

// String returns "unsigned", "signed_untrusted" or "trusted".
func (a Authenticity) String() string {
	if _, ok := a.TrustedKey(); ok {
		return "trusted"
	}
	var s string
	_ = json.Unmarshal(a, &s)
	return s
}

// VerifyResult reports a verification that passed.
type VerifyResult struct {
	Snapshot     string       `json:"snapshot"`
	Integrity    string       `json:"integrity"`
	Authenticity Authenticity `json:"authenticity"`
}

// RestoreResult describes a reconstruction.
type RestoreResult struct {
	Authenticity Authenticity `json:"authenticity"`
	Report       struct {
		Snapshot  string `json:"snapshot"`
		Files     uint64 `json:"files"`
		Bytes     uint64 `json:"bytes"`
		ElapsedMs uint64 `json:"elapsed_ms"`
	} `json:"report"`
}

// DiffResult lists the paths that differ between two snapshots.
type DiffResult struct {
	Changes []struct {
		Path string `json:"path"`
		// Change is "added", "removed", "modified" or "metadata".
		Change string `json:"change"`
	} `json:"changes"`
	NewBytes    uint64 `json:"new_bytes"`
	NewBlobs    uint64 `json:"new_blobs"`
	SharedBytes uint64 `json:"shared_bytes"`
}

// ExportResult describes a written bundle.
type ExportResult struct {
	Snapshot       string `json:"snapshot"`
	Bytes          uint64 `json:"bytes"`
	Objects        uint64 `json:"objects"`
	OmittedObjects uint64 `json:"omitted_objects"`
	// Complete is false for a .snap.delta, which needs its bases.
	Complete bool `json:"complete"`
}

// ImportResult describes an imported bundle.
type ImportResult struct {
	Snapshot      string `json:"snapshot"`
	Objects       uint64 `json:"objects"`
	StoredBytes   uint64 `json:"stored_bytes"`
	FetchedBytes  uint64 `json:"fetched_bytes"`
	ImportedBytes uint64 `json:"imported_bytes"`
}

// TransferResult describes a push or pull.
type TransferResult struct {
	Snapshot      string `json:"snapshot"`
	ArtifactBytes uint64 `json:"artifact_bytes"`
	ReusedBytes   uint64 `json:"reused_bytes"`
	MissingBytes  uint64 `json:"missing_bytes"`
	ObjectsSent   uint64 `json:"objects_sent"`
	PayloadBytes  uint64 `json:"payload_bytes"`
	ManifestBytes uint64 `json:"manifest_bytes"`
	ProtocolBytes uint64 `json:"protocol_bytes"`
	UpToDate      bool   `json:"up_to_date"`
	Activated     bool   `json:"activated"`
	// Previous is, after an activation, the release that was current before
	// (equal to Snapshot when nothing changed).
	Previous  *string `json:"previous"`
	ElapsedMs uint64  `json:"elapsed_ms"`
}

// CurrentRelease is the active release of a release root.
type CurrentRelease struct {
	Snapshot string `json:"snapshot"`
	// Dir is the release directory to load or serve.
	Dir      string  `json:"dir"`
	Previous *string `json:"previous"`
}

// DeploymentResult describes a deployment to a hosting platform.
type DeploymentResult struct {
	Snapshot string `json:"snapshot"`
	// Platform is netlify, vercel or cloudflare-pages.
	Platform string `json:"platform"`
	// Deployment is the platform's deployment identifier.
	Deployment string `json:"deployment"`
	// URL is where the deployment is served, when the platform reports it.
	URL     *string `json:"url"`
	Preview bool    `json:"preview"`
	Files   uint64  `json:"files"`
	// UploadedFiles counts files the platform lacked.
	UploadedFiles uint64 `json:"uploaded_files"`
	UploadedBytes uint64 `json:"uploaded_bytes"`
	// ReusedBytes counts bytes of files the platform already held.
	ReusedBytes uint64 `json:"reused_bytes"`
	ElapsedMs   uint64 `json:"elapsed_ms"`
}

// ActivateResult describes an activation.
type ActivateResult struct {
	Snapshot string  `json:"snapshot"`
	Previous *string `json:"previous"`
	// Materialized is false when a retained release directory was reused.
	Materialized bool     `json:"materialized"`
	Recycled     *string  `json:"recycled"`
	WrittenBytes uint64   `json:"written_bytes"`
	Removed      []string `json:"removed"`
	ElapsedMs    uint64   `json:"elapsed_ms"`
}

// SyncResult describes a Sync.
type SyncResult struct {
	// Snapshot is the snapshot the reference names.
	Snapshot string `json:"snapshot"`
	// Changed reports whether the release root changed (with DryRun: would
	// change).
	Changed   bool            `json:"changed"`
	Fetched   *TransferResult `json:"fetched"`
	Activated *ActivateResult `json:"activated"`
	DryRun    bool            `json:"dry_run"`
}

// HistoryResult lists the store's events and references.
type HistoryResult struct {
	History []struct {
		// Time is seconds since the Unix epoch.
		Time     int64  `json:"time"`
		Event    string `json:"event"`
		Snapshot string `json:"snapshot"`
	} `json:"history"`
	Refs []struct {
		Name     string `json:"name"`
		Snapshot string `json:"snapshot"`
	} `json:"refs"`
}

// GcResult describes a garbage collection.
type GcResult struct {
	SnapshotsRemoved uint64 `json:"snapshots_removed"`
	ObjectsRemoved   uint64 `json:"objects_removed"`
	BytesRemoved     uint64 `json:"bytes_removed"`
	ManifestsRemoved uint64 `json:"manifests_removed"`
	ObjectsRetained  uint64 `json:"objects_retained"`
	TempFilesRemoved uint64 `json:"temp_files_removed"`
}

// KeyResult names a signing key's public half.
type KeyResult struct {
	// PublicKey is "ed25519:<hex>", for TrustOptions.TrustedKeys.
	PublicKey     string `json:"public_key"`
	SecretKeyFile string `json:"secret_key_file,omitempty"`
}

// DistributeNodeResult is one node's outcome in a DistributeResult.
type DistributeNodeResult struct {
	Name   string `json:"name"`
	Region string `json:"region,omitempty"`
	// Role is "seed", "peer" or "direct".
	Role     string `json:"role"`
	OK       bool   `json:"ok"`
	Error    string `json:"error,omitempty"`
	Attempts int    `json:"attempts"`
	// ElapsedMs is the last attempt's time.
	ElapsedMs uint64 `json:"elapsed_ms"`
	Changed   bool   `json:"changed"`
	// OriginBytes were received from the source (bucket or origin node).
	// Byte counts are the last attempt's: what a failed attempt received
	// counts as reused by the next.
	OriginBytes uint64 `json:"origin_bytes"`
	// PeerBytes were received from other nodes; CrossRegionBytes of them
	// from nodes in another region.
	PeerBytes            uint64 `json:"peer_bytes"`
	CrossRegionBytes     uint64 `json:"cross_region_bytes"`
	ReusedBytes          uint64 `json:"reused_bytes"`
	Reassigned           uint64 `json:"reassigned"`
	VerificationFailures uint64 `json:"verification_failures"`
}

// DistributeResult reports a fleet distribution.
type DistributeResult struct {
	Snapshot             string                 `json:"snapshot"`
	Fleet                string                 `json:"fleet"`
	Mesh                 bool                   `json:"mesh"`
	Nodes                int                    `json:"nodes"`
	Completed            int                    `json:"completed"`
	Failed               int                    `json:"failed"`
	Seeds                []string               `json:"seeds"`
	OriginBytes          uint64                 `json:"origin_bytes"`
	PeerBytes            uint64                 `json:"peer_bytes"`
	CrossRegionBytes     uint64                 `json:"cross_region_bytes"`
	ReusedBytes          uint64                 `json:"reused_bytes"`
	Reassigned           uint64                 `json:"reassigned"`
	VerificationFailures uint64                 `json:"verification_failures"`
	ElapsedMs            uint64                 `json:"elapsed_ms"`
	NodeResults          []DistributeNodeResult `json:"node_results"`
}
