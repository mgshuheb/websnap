package websnap_test

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha1"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/mgshuheb/websnap/go"
)

// client returns a Client with a fresh store, using WEBSNAP_BIN, the
// repository's release build or websnap on PATH.
func client(t *testing.T) *websnap.Client {
	t.Helper()
	bin := os.Getenv("WEBSNAP_BIN")
	if bin == "" {
		exe := "websnap"
		if runtime.GOOS == "windows" {
			exe += ".exe"
		}
		if p, err := filepath.Abs(filepath.Join("..", "target", "release", exe)); err == nil {
			if _, err := os.Stat(p); err == nil {
				bin = p
			}
		}
	}
	if bin == "" {
		p, err := exec.LookPath("websnap")
		if err != nil {
			t.Skip("websnap binary not found; set WEBSNAP_BIN or build with cargo build --release -p websnap-cli")
		}
		bin = p
	}
	return &websnap.Client{Binary: bin, Store: filepath.Join(t.TempDir(), "store"), NoFsync: true}
}

func app(t *testing.T, dir, extra string) {
	t.Helper()
	must(t, os.MkdirAll(filepath.Join(dir, "assets"), 0o755))
	must(t, os.WriteFile(filepath.Join(dir, "index.html"), []byte(`<script src="assets/app.js"></script>`), 0o644))
	must(t, os.WriteFile(filepath.Join(dir, "assets", "app.js"), []byte(`console.log("app")`+extra), 0o644))
	big := make([]byte, 300_000)
	_, _ = rand.Read(big)
	if _, err := os.Stat(filepath.Join(dir, "assets", "big.bin")); err != nil {
		must(t, os.WriteFile(filepath.Join(dir, "assets", "big.bin"), big, 0o644))
	}
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func TestRoundTrip(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	app(t, filepath.Join(dir, "src"), "")
	p, err := ws.Pack(ctx, filepath.Join(dir, "src"), &websnap.PackOptions{Name: "v1"})
	must(t, err)
	if !strings.HasPrefix(p.Snapshot, "b3:") || p.Files != 3 {
		t.Fatalf("unexpected pack result %+v", p)
	}
	again, err := ws.Pack(ctx, filepath.Join(dir, "src"), nil)
	must(t, err)
	if again.Snapshot != p.Snapshot || again.NewBlobs != 0 {
		t.Fatalf("packing is not deterministic: %+v", again)
	}
	info, err := ws.Inspect(ctx, "v1", true)
	must(t, err)
	if info.Descriptor.Snapshot != p.Snapshot || len(info.Entries) == 0 {
		t.Fatalf("unexpected inspect result %+v", info)
	}
	v, err := ws.Verify(ctx, "v1", nil)
	must(t, err)
	if v.Integrity != "passed" || v.Authenticity.String() != "unsigned" {
		t.Fatalf("unexpected verify result %+v", v)
	}
	out := filepath.Join(dir, "out")
	r, err := ws.Restore(ctx, p.Snapshot, out, nil)
	must(t, err)
	if r.Report.Files != 3 {
		t.Fatalf("restored %d files", r.Report.Files)
	}
	if b, _ := os.ReadFile(filepath.Join(out, "assets", "app.js")); string(b) != `console.log("app")` {
		t.Fatalf("restored %q", b)
	}
	// A value that starts with "-" stays a value.
	wd, err := os.Getwd()
	must(t, err)
	must(t, os.Chdir(dir))
	defer func() { must(t, os.Chdir(wd)) }()
	if _, err := ws.Restore(ctx, p.Snapshot, "-out", nil); err != nil {
		t.Fatalf("restoring to -out: %v", err)
	}
	if _, err := os.Stat(filepath.Join(dir, "-out", "index.html")); err != nil {
		t.Fatal(err)
	}
	must(t, ws.Tag(ctx, "v1-copy", "v1"))
	h, err := ws.History(ctx)
	must(t, err)
	if len(h.Refs) != 2 {
		t.Fatalf("refs %+v", h.Refs)
	}
	ver, err := ws.Version(ctx)
	must(t, err)
	if ver == "" {
		t.Fatal("no version")
	}
}

func TestErrors(t *testing.T) {
	ctx, ws := context.Background(), client(t)
	_, err := ws.Inspect(ctx, "missing", false)
	var e *websnap.Error
	if !errors.As(err, &e) || !errors.Is(err, websnap.ErrNotFound) || e.ExitCode != 4 {
		t.Fatalf("got %#v", err)
	}
	// Values that look like flags stay values.
	_, err = ws.Inspect(ctx, "--help", false)
	if !errors.Is(err, websnap.ErrNotFound) {
		t.Fatalf("a snapshot named --help: %v", err)
	}
	_, err = (&websnap.Client{Binary: filepath.Join(t.TempDir(), "absent")}).History(ctx)
	if err == nil || errors.As(err, &e) {
		t.Fatalf("a missing binary: %v", err)
	}
}

func TestSignatures(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	app(t, filepath.Join(dir, "src"), "")
	keyFile := filepath.Join(dir, "release.key")
	k, err := ws.GenerateKey(ctx, keyFile)
	must(t, err)
	if !strings.HasPrefix(k.PublicKey, "ed25519:") {
		t.Fatalf("key %+v", k)
	}
	if pk, err := ws.PublicKey(ctx, keyFile); err != nil || pk.PublicKey != k.PublicKey {
		t.Fatalf("public key %+v %v", pk, err)
	}
	if _, err := ws.GenerateKey(ctx, keyFile); !errors.Is(err, websnap.ErrIO) {
		t.Fatalf("overwrote a key: %v", err)
	}
	p, err := ws.Pack(ctx, filepath.Join(dir, "src"), &websnap.PackOptions{SigningKey: keyFile})
	must(t, err)
	trust := &websnap.TrustOptions{TrustedKeys: []string{k.PublicKey}, RequireSignature: true}
	v, err := ws.Verify(ctx, p.Snapshot, trust)
	must(t, err)
	if key, ok := v.Authenticity.TrustedKey(); !ok || key != k.PublicKey {
		t.Fatalf("authenticity %s", v.Authenticity)
	}
	other, err := ws.GenerateKey(ctx, filepath.Join(dir, "other.key"))
	must(t, err)
	_, err = ws.Restore(ctx, p.Snapshot, filepath.Join(dir, "out"), &websnap.RestoreOptions{
		TrustOptions: websnap.TrustOptions{TrustedKeys: []string{other.PublicKey}, RequireSignature: true},
	})
	if !errors.Is(err, websnap.ErrAuthentication) {
		t.Fatalf("untrusted restore: %v", err)
	}
	if _, err := os.Stat(filepath.Join(dir, "out")); !os.IsNotExist(err) {
		t.Fatal("a refused restore wrote output")
	}
}

func TestBundles(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	src := filepath.Join(dir, "src")
	app(t, src, "")
	a, err := ws.Pack(ctx, src, nil)
	must(t, err)
	app(t, src, "\n// v2")
	b, err := ws.Pack(ctx, src, nil)
	must(t, err)
	d, err := ws.Diff(ctx, a.Snapshot, b.Snapshot)
	must(t, err)
	if len(d.Changes) != 1 || d.Changes[0].Change != "modified" {
		t.Fatalf("diff %+v", d)
	}
	full, err := ws.Export(ctx, a.Snapshot, filepath.Join(dir, "a.snap"))
	must(t, err)
	delta, err := ws.Export(ctx, b.Snapshot, filepath.Join(dir, "b.snap.delta"), a.Snapshot)
	must(t, err)
	if delta.Bytes >= full.Bytes || delta.Complete {
		t.Fatalf("delta %+v, full %+v", delta, full)
	}
	other := &websnap.Client{Binary: ws.Binary, Store: filepath.Join(dir, "other")}
	_, err = other.Import(ctx, filepath.Join(dir, "a.snap"), nil)
	must(t, err)
	imp, err := other.Import(ctx, filepath.Join(dir, "b.snap.delta"), nil)
	must(t, err)
	if imp.Snapshot != b.Snapshot {
		t.Fatalf("imported %s", imp.Snapshot)
	}
}

func TestPushAndRollback(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	src, site := filepath.Join(dir, "src"), filepath.Join(dir, "site")
	if cur, err := ws.Current(ctx, site); err != nil || cur != nil {
		t.Fatalf("current before any activation: %v %v", cur, err)
	}
	app(t, src, "")
	a, err := ws.Pack(ctx, src, nil)
	must(t, err)
	first, err := ws.Push(ctx, a.Snapshot, site, &websnap.PushOptions{Activate: true})
	must(t, err)
	if !first.Activated || first.Previous != nil {
		t.Fatalf("first push %+v", first)
	}
	app(t, src, "\n// v2")
	b, err := ws.Pack(ctx, src, nil)
	must(t, err)
	second, err := ws.Push(ctx, b.Snapshot, site, &websnap.PushOptions{Activate: true})
	must(t, err)
	if second.PayloadBytes > 1000 || second.Previous == nil || *second.Previous != a.Snapshot {
		t.Fatalf("second push %+v", second)
	}
	rb, err := ws.Rollback(ctx, site, "", nil)
	must(t, err)
	if rb.Snapshot != a.Snapshot || rb.Materialized {
		t.Fatalf("rollback %+v", rb)
	}
	cur, err := ws.Current(ctx, site)
	must(t, err)
	if cur == nil || cur.Snapshot != a.Snapshot || cur.Previous == nil || *cur.Previous != b.Snapshot {
		t.Fatalf("current %+v", cur)
	}
	if _, err := os.Stat(filepath.Join(cur.Dir, "index.html")); err != nil {
		t.Fatal(err)
	}
	if _, err := ws.Rollback(ctx, site, b.Snapshot[:12], &websnap.RollbackOptions{KeepReleases: 2}); err != nil {
		t.Fatal(err)
	}

	// Server-side hooks: a failing after hook with on_failure = "rollback"
	// returns ErrHook and leaves the release that was current active.
	hooks := filepath.Join(dir, "hooks.toml")
	must(t, os.WriteFile(hooks, []byte("[[after_activate]]\ncommand = [\"false\"]\non_failure = \"rollback\"\n"), 0o600))
	_, err = ws.Rollback(ctx, site, "", &websnap.RollbackOptions{Hooks: hooks})
	if !errors.Is(err, websnap.ErrHook) {
		t.Fatalf("rollback with a failing hook: %v", err)
	}
	var we *websnap.Error
	if !errors.As(err, &we) || we.ExitCode != 9 || !strings.Contains(we.Message, "rolled back to "+b.Snapshot) {
		t.Fatalf("hook error %#v", err)
	}
}

func TestProgressAndCancel(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("cancellation on Windows ends the process instead of interrupting it")
	}
	ws, dir := client(t), t.TempDir()
	src := filepath.Join(dir, "src")
	must(t, os.MkdirAll(src, 0o755))
	buf := make([]byte, 2000)
	for i := 0; i < 20000; i++ {
		_, _ = rand.Read(buf)
		must(t, os.WriteFile(filepath.Join(src, "f"+strconv.Itoa(i)), buf, 0o644))
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var events atomic.Int32
	ws.Progress = func(p websnap.Progress) {
		if events.Add(1) == 1 {
			cancel()
		}
	}
	start := time.Now()
	_, err := ws.Pack(ctx, src, &websnap.PackOptions{Name: "v1"})
	if !errors.Is(err, websnap.ErrCancelled) || !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled pack returned %v", err)
	}
	if time.Since(start) > 30*time.Second {
		t.Fatal("cancellation took too long")
	}
	ws.Progress = nil
	h, err := ws.History(context.Background())
	must(t, err)
	if len(h.Refs) != 0 {
		t.Fatalf("a cancelled pack published %+v", h.Refs)
	}

	var phases bytes.Buffer
	ws.Progress = func(p websnap.Progress) { phases.WriteString(p.Phase + " ") }
	_, err = ws.Pack(context.Background(), src, nil)
	must(t, err)
	if !strings.Contains(phases.String(), "pack") {
		t.Fatalf("progress phases %q", phases.String())
	}
}

// TestBucket runs against an S3-compatible endpoint given in
// WEBSNAP_TEST_S3_ENDPOINT with a bucket named "releases" (such as moto's
// server, which CI starts).
func TestBucket(t *testing.T) {
	endpoint := os.Getenv("WEBSNAP_TEST_S3_ENDPOINT")
	if endpoint == "" {
		t.Skip("WEBSNAP_TEST_S3_ENDPOINT is not set")
	}
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	ws.Env = []string{"AWS_ACCESS_KEY_ID=test", "AWS_SECRET_ACCESS_KEY=test", "AWS_REGION=us-east-1", "AWS_ENDPOINT_URL=" + endpoint}
	bucket := "s3://releases/go-" + strconv.FormatInt(time.Now().UnixNano(), 36)
	src, root := filepath.Join(dir, "src"), filepath.Join(dir, "srv")
	app(t, src, "")
	k, err := ws.GenerateKey(ctx, filepath.Join(dir, "release.key"))
	must(t, err)
	trust := websnap.TrustOptions{TrustedKeys: []string{k.PublicKey}, RequireSignature: true}
	a, err := ws.Pack(ctx, src, &websnap.PackOptions{Name: "production", SigningKey: filepath.Join(dir, "release.key")})
	must(t, err)
	_, err = ws.Push(ctx, "production", bucket, &websnap.PushOptions{AllowHTTP: true})
	must(t, err)

	plan, err := ws.Sync(ctx, bucket, "production", root, &websnap.SyncOptions{TrustOptions: trust, AllowHTTP: true, DryRun: true})
	must(t, err)
	if !plan.Changed || !plan.DryRun || plan.Snapshot != a.Snapshot {
		t.Fatalf("dry run %+v", plan)
	}
	opts := &websnap.SyncOptions{TrustOptions: trust, AllowHTTP: true}
	first, err := ws.Sync(ctx, bucket, "production", root, opts)
	must(t, err)
	if !first.Changed || first.Fetched == nil || first.Fetched.ArtifactBytes < 300_000 {
		t.Fatalf("first sync %+v", first)
	}

	// Follow picks up the next release.
	fctx, stop := context.WithCancel(ctx)
	changes := make(chan *websnap.SyncResult, 1)
	done := make(chan error, 1)
	go func() {
		done <- ws.Follow(fctx, bucket, "production", root, 200*time.Millisecond, opts, func(r *websnap.SyncResult) { changes <- r })
	}()
	app(t, src, "\n// v2")
	b, err := ws.Pack(ctx, src, &websnap.PackOptions{Name: "production", SigningKey: filepath.Join(dir, "release.key")})
	must(t, err)
	_, err = ws.Push(ctx, "production", bucket, &websnap.PushOptions{AllowHTTP: true})
	must(t, err)
	select {
	case r := <-changes:
		if r.Snapshot != b.Snapshot || r.Fetched.PayloadBytes > 1000 || r.Activated == nil || *r.Activated.Previous != a.Snapshot {
			t.Fatalf("followed change %+v", r)
		}
	case <-time.After(30 * time.Second):
		t.Fatal("Follow did not pick up the new release")
	}
	stop()
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

// netlifyMock stands in for Netlify's deploy API: digests in, missing
// digests out, uploads by path, then a ready deploy.
func netlifyMock(t *testing.T) (*httptest.Server, *atomic.Int64) {
	var mu sync.Mutex
	held := map[string]bool{}
	var required []string
	uploads := new(atomic.Int64)
	reply := func(w http.ResponseWriter, status int, v any) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		_ = json.NewEncoder(w).Encode(v)
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if r.Header.Get("Authorization") != "Bearer go-token" {
			reply(w, 401, map[string]string{"message": "unauthorized"})
			return
		}
		mu.Lock()
		defer mu.Unlock()
		switch {
		case r.Method == "POST" && r.URL.Path == "/sites/site1/deploys":
			var req struct {
				Files map[string]string `json:"files"`
			}
			must(t, json.Unmarshal(body, &req))
			required = required[:0]
			for _, s := range req.Files {
				if !held[s] && !slices.Contains(required, s) {
					required = append(required, s)
				}
			}
			reply(w, 200, map[string]any{"id": "d1", "state": "prepared", "required": required})
		case r.Method == "PUT" && strings.HasPrefix(r.URL.Path, "/deploys/d1/files/"):
			sum := sha1.Sum(body)
			held[hex.EncodeToString(sum[:])] = true
			uploads.Add(1)
			reply(w, 200, map[string]any{})
		case r.Method == "GET" && r.URL.Path == "/sites/site1/deploys/d1":
			state := "ready"
			for _, s := range required {
				if !held[s] {
					state = "prepared"
				}
			}
			reply(w, 200, map[string]any{"id": "d1", "state": state, "ssl_url": "https://site1.netlify.app"})
		default:
			reply(w, 404, map[string]string{"message": "not found"})
		}
	}))
	t.Cleanup(srv.Close)
	return srv, uploads
}

func TestDeploy(t *testing.T) {
	c := client(t)
	ctx := context.Background()
	srv, uploads := netlifyMock(t)
	c.Env = []string{"WEBSNAP_NETLIFY_API_URL=" + srv.URL, "NETLIFY_AUTH_TOKEN=go-token"}
	src := filepath.Join(t.TempDir(), "src")
	app(t, src, "")
	a, err := c.Pack(ctx, src, nil)
	must(t, err)
	first, err := c.Deploy(ctx, a.Snapshot, "netlify://site1", &websnap.DeployOptions{AllowHTTP: true})
	must(t, err)
	if first.Platform != "netlify" || first.URL == nil || *first.URL != "https://site1.netlify.app" || first.UploadedFiles != first.Files {
		t.Fatalf("first deploy: %+v", first)
	}
	app(t, src, "\n// v2")
	b, err := c.Pack(ctx, src, nil)
	must(t, err)
	second, err := c.Deploy(ctx, b.Snapshot, "netlify://site1", &websnap.DeployOptions{AllowHTTP: true, Preview: true, Branch: "main"})
	must(t, err)
	if second.UploadedFiles != 1 || !second.Preview || uploads.Load() != int64(first.Files)+1 {
		t.Fatalf("second deploy: %+v, %d uploads", second, uploads.Load())
	}
	if _, err := c.Deploy(ctx, a.Snapshot, t.TempDir(), nil); !errors.Is(err, websnap.ErrInvalidInput) {
		t.Fatalf("a directory is not a hosting platform: %v", err)
	}
	c.Env = []string{"WEBSNAP_NETLIFY_API_URL=" + srv.URL, "NETLIFY_AUTH_TOKEN=wrong"}
	_, err = c.Deploy(ctx, a.Snapshot, "netlify://site1", &websnap.DeployOptions{AllowHTTP: true})
	if !errors.Is(err, websnap.ErrAuthentication) || strings.Contains(err.Error(), "wrong") {
		t.Fatalf("a refused token: %v", err)
	}
}

func TestReleaseThreshold(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	src := filepath.Join(dir, "src")
	app(t, src, "")
	keys := []string{filepath.Join(dir, "a.key"), filepath.Join(dir, "b.key")}
	var pubs []string
	for _, k := range keys {
		r, err := ws.GenerateKey(ctx, k)
		must(t, err)
		pubs = append(pubs, r.PublicKey)
	}
	bucket := "file://" + filepath.ToSlash(filepath.Join(dir, "bucket"))
	if !strings.HasPrefix(bucket, "file:///") {
		bucket = "file:///" + strings.TrimPrefix(bucket, "file://")
	}
	_, err := ws.Pack(ctx, src, &websnap.PackOptions{Name: "stable"})
	must(t, err)
	trust := websnap.TrustOptions{TrustedKeys: pubs, Threshold: 2, MaxAge: time.Hour, StateDir: filepath.Join(dir, "state")}
	reader := *ws
	reader.Store = filepath.Join(dir, "reader")
	_, err = ws.Push(ctx, "stable", bucket, &websnap.PushOptions{SigningKey: keys[0]})
	must(t, err)
	if _, err := reader.Pull(ctx, bucket, "stable", &websnap.PullOptions{TrustOptions: trust}); err == nil {
		t.Fatal("one of two signatures was accepted")
	}
	_, err = ws.Push(ctx, "stable", bucket, &websnap.PushOptions{SigningKey: keys[0], SigningKeys: keys[1:]})
	must(t, err)
	_, err = reader.Pull(ctx, bucket, "stable", &websnap.PullOptions{TrustOptions: trust})
	must(t, err)
}

const testFleet = "[fleet]\nname = \"web\"\n\n[distribution]\nroot = \"/srv/app\"\nretries = 0\n\n" +
	"[[nodes]]\nname = \"node-1\"\naddress = \"127.0.0.1:8418\"\n\n" +
	"[[nodes]]\nname = \"node-2\"\naddress = \"127.0.0.1:8419\"\n"

func TestDistribute(t *testing.T) {
	ctx, ws, dir := context.Background(), client(t), t.TempDir()
	app(t, filepath.Join(dir, "src"), "")
	p, err := ws.Pack(ctx, filepath.Join(dir, "src"), nil)
	must(t, err)
	fleet := filepath.Join(dir, "fleet.toml")
	must(t, os.WriteFile(fleet, []byte(testFleet), 0o644))
	// No host is reachable: an SSH program that does not exist, on any platform.
	ws.Env = []string{"WEBSNAP_SSH=websnap-test-no-such-ssh"}
	var last websnap.Progress
	ws.Progress = func(p websnap.Progress) {
		if p.Phase == "distribute" {
			last = p
		}
	}
	bucket := "file://" + filepath.ToSlash(filepath.Join(dir, "bucket"))
	if !strings.HasPrefix(bucket, "file:///") {
		bucket = "file:///" + strings.TrimPrefix(bucket, "file://")
	}

	// Nodes that fail still give a report, not an error.
	r, err := ws.Distribute(ctx, p.Snapshot, fleet, &websnap.DistributeOptions{Origin: bucket, Direct: true})
	must(t, err)
	if r.Snapshot != p.Snapshot || r.Fleet != "web" || r.Mesh || r.Nodes != 2 || r.Failed != 2 || len(r.NodeResults) != 2 {
		t.Fatalf("report: %+v", r)
	}
	// Nodes, not bytes; both count once they are out of attempts.
	if last.Done != 2 || last.Total != 2 {
		t.Fatalf("progress: %+v", last)
	}
	for _, n := range r.NodeResults {
		if n.OK || n.Role != "direct" || n.Error == "" || (n.Name != "node-1" && n.Name != "node-2") {
			t.Fatalf("node: %+v", n)
		}
	}
	// The snapshot was published to the bucket first.
	if _, err := os.Stat(filepath.Join(dir, "bucket", "snapshots", p.Snapshot[3:]+".snap.json")); err != nil {
		t.Fatal(err)
	}
	// Errors before any node is tried are errors.
	if _, err := ws.Distribute(ctx, p.Snapshot, fleet, nil); !errors.Is(err, websnap.ErrInvalidInput) {
		t.Fatalf("without origin or credentials: %v", err)
	}
}
