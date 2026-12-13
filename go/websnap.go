// Package websnap drives the websnap command-line tool from Go: package
// directories as content-addressed snapshots, verify and sign them, and
// distribute them to release roots over SSH and to object storage,
// transferring only the content a destination lacks.
//
// Every method runs the websnap binary with an argument list (never a
// shell), parses its JSON output into typed results, and reports failures as
// *Error values with a stable Kind. Cancelling the context interrupts the
// command, which stops at its next checkpoint and leaves stores, outputs and
// release roots in their previous state.
//
// A zero Client uses the websnap binary on PATH and the default store:
//
//	var ws websnap.Client
//	snap, err := ws.Pack(ctx, "dist", &websnap.PackOptions{Name: "web"})
//	...
//	_, err = ws.Push(ctx, "web", "s3://releases/shop", nil)
package websnap

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"runtime"
	"strings"
	"sync"
	"time"
)

// Client runs websnap commands. Its fields are read on every call; a Client
// may be used from several goroutines when they are not changed meanwhile.
type Client struct {
	// Binary is the websnap executable. Default: "websnap" on PATH.
	Binary string
	// Store is the content store directory. Default: $WEBSNAP_STORE, then the
	// per-user cache directory.
	Store string
	// NoFsync skips fsync. Faster, but a power loss may lose recent writes.
	NoFsync bool
	// Env is added to the environment of each command, for example bucket
	// credentials such as AWS_ACCESS_KEY_ID. The process environment is
	// inherited too.
	Env []string
	// Progress, when set, receives progress reports from long operations,
	// from a separate goroutine.
	Progress func(Progress)
	// Log, when set, receives the command's other diagnostics, such as
	// retry warnings, one line at a time.
	Log func(string)
	// CancelGrace is how long a cancelled command may take to stop before it
	// is killed. Default 10s.
	CancelGrace time.Duration
}

// Progress reports how far an operation has come. Bytes are logical content
// bytes.
type Progress struct {
	// Phase is "pack", "restore", "send", "receive" or "import".
	Phase string `json:"phase"`
	Done  uint64 `json:"done"`
	Total uint64 `json:"total"`
}

// Error is a failure reported by websnap.
type Error struct {
	// Kind is stable across releases: one of the Err* values' kinds, such as
	// "integrity", "not_found" or "authentication".
	Kind    string
	Message string
	// Transient failures may succeed when retried. Transfers already retry
	// them a few times before failing.
	Transient bool
	// ExitCode is the command's exit status.
	ExitCode int
	cause    error
}

func (e *Error) Error() string { return "websnap: " + e.Message }

// Is reports whether target is the sentinel for e's kind, so that
// errors.Is(err, websnap.ErrNotFound) works.
func (e *Error) Is(target error) bool {
	k, ok := target.(kind)
	return ok && string(k) == e.Kind
}

// Unwrap returns the context's error for a cancelled call.
func (e *Error) Unwrap() error { return e.cause }

type kind string

func (k kind) Error() string { return "websnap: " + strings.ReplaceAll(string(k), "_", " ") }

// Sentinels for errors.Is.
var (
	ErrIO             error = kind("io")
	ErrInvalidInput   error = kind("invalid_input")
	ErrNotFound       error = kind("not_found")
	ErrIntegrity      error = kind("integrity")
	ErrLimit          error = kind("limit")
	ErrUnsupported    error = kind("unsupported")
	ErrAuthentication error = kind("authentication")
	ErrProtocol       error = kind("protocol")
	ErrTransport      error = kind("transport")
	ErrConflict       error = kind("conflict")
	ErrCancelled      error = kind("cancelled")
)

// run executes `websnap [global] <cmd...> [-- positional...]` and decodes its
// JSON result into out, which may be nil.
func (c *Client) run(ctx context.Context, out any, cmd []string, positional ...string) error {
	bin := c.Binary
	if bin == "" {
		bin = "websnap"
	}
	args := []string{"--json"}
	if c.Store != "" {
		args = append(args, "--store", c.Store)
	}
	if c.NoFsync {
		args = append(args, "--no-fsync")
	}
	if c.Progress != nil {
		args = append(args, "--progress")
	}
	args = append(args, cmd...)
	if len(positional) > 0 {
		// Positional values that start with "-" stay values.
		args = append(append(args, "--"), positional...)
	}

	x := exec.CommandContext(ctx, bin, args...)
	x.Env = append(os.Environ(), c.Env...)
	x.Cancel = func() error {
		if runtime.GOOS == "windows" {
			return x.Process.Kill()
		}
		return x.Process.Signal(os.Interrupt)
	}
	x.WaitDelay = c.CancelGrace
	if x.WaitDelay == 0 {
		x.WaitDelay = 10 * time.Second
	}
	var stdout bytes.Buffer
	x.Stdout = &stdout
	stderr, err := x.StderrPipe()
	if err != nil {
		return err
	}
	if err := x.Start(); err != nil {
		return fmt.Errorf("websnap: cannot run %s: %w", bin, err)
	}
	var diag tail
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		c.readStderr(stderr, &diag)
	}()
	wg.Wait()
	waitErr := x.Wait()

	line := lastJSONLine(stdout.Bytes())
	var envelope struct {
		Error *struct {
			Kind      string `json:"kind"`
			Message   string `json:"message"`
			Transient bool   `json:"transient"`
		} `json:"error"`
	}
	if line != nil {
		_ = json.Unmarshal(line, &envelope)
	}
	code := x.ProcessState.ExitCode()
	if envelope.Error != nil {
		e := &Error{Kind: envelope.Error.Kind, Message: envelope.Error.Message, Transient: envelope.Error.Transient, ExitCode: code}
		if e.Kind == "cancelled" {
			e.cause = ctx.Err()
		}
		return e
	}
	if waitErr != nil {
		if ctx.Err() != nil {
			return &Error{Kind: "cancelled", Message: "operation cancelled", ExitCode: code, cause: ctx.Err()}
		}
		msg := strings.TrimSpace(diag.String())
		if msg == "" {
			msg = waitErr.Error()
		}
		return &Error{Kind: "io", Message: msg, ExitCode: code}
	}
	if out == nil || line == nil {
		return nil
	}
	if err := json.Unmarshal(line, out); err != nil {
		return fmt.Errorf("websnap: unexpected output: %w", err)
	}
	return nil
}

// readStderr dispatches progress lines and keeps the rest for error messages.
func (c *Client) readStderr(r io.Reader, diag *tail) {
	s := bufio.NewScanner(r)
	s.Buffer(make([]byte, 64*1024), 1024*1024)
	for s.Scan() {
		line := s.Text()
		if c.Progress != nil && strings.HasPrefix(line, `{"`) {
			var p Progress
			if json.Unmarshal([]byte(line), &p) == nil && p.Phase != "" {
				c.Progress(p)
				continue
			}
		}
		if c.Log != nil {
			c.Log(line)
		}
		diag.add(line)
	}
	_, _ = io.Copy(io.Discard, r)
}

func lastJSONLine(b []byte) []byte {
	lines := bytes.Split(bytes.TrimSpace(b), []byte("\n"))
	for i := len(lines) - 1; i >= 0; i-- {
		l := bytes.TrimSpace(lines[i])
		if len(l) > 0 && l[0] == '{' {
			return l
		}
	}
	return nil
}

// tail keeps the last few diagnostic lines.
type tail struct{ lines []string }

func (t *tail) add(l string) {
	if t.lines = append(t.lines, l); len(t.lines) > 20 {
		t.lines = t.lines[1:]
	}
}

func (t *tail) String() string { return strings.Join(t.lines, "\n") }

func execOutput(ctx context.Context, bin string, args ...string) (string, error) {
	out, err := exec.CommandContext(ctx, bin, args...).Output()
	if err != nil {
		return "", fmt.Errorf("websnap: cannot run %s: %w", bin, err)
	}
	return strings.TrimSpace(string(out)), nil
}

func splitFields(s string) []string { return strings.Fields(s) }
