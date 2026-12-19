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
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"strings"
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

// Progress reports how far an operation has come.
type Progress struct {
	// Phase is "pack", "restore", "send", "receive", "import" or
	// "distribute". Done and Total count logical content bytes, except in
	// "distribute", where they count the fleet's nodes.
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
	// ErrHook: a server-side activation hook failed, timed out or could not
	// start.
	ErrHook error = kind("hook")
)

// run executes `websnap [global] <cmd...> [-- positional...]` and decodes its
// JSON result into out, which may be nil.
func (c *Client) run(ctx context.Context, out any, cmd []string, positional ...string) error {
	return c.exec(ctx, out, false, cmd, positional...)
}

// exec is run; with report, a command that prints its result and then fails
// (distribute, when nodes were not updated) decodes that result into out and
// returns no error, so the caller can see which nodes failed.
func (c *Client) exec(ctx context.Context, out any, report bool, cmd []string, positional ...string) error {
	bin := c.Binary
	if bin == "" {
		bin = "websnap"
	}
	args := []string{"--json"}
	if c.Store != "" {
		args = append(args, "--store="+c.Store)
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
	var diag tail
	x.Stdout = &stdout
	// exec copies stderr and, with WaitDelay, stops waiting for it even if a
	// child such as ssh keeps it open after cancellation.
	x.Stderr = &lineWriter{line: func(l string) { c.stderrLine(l, &diag) }}
	if err := x.Start(); err != nil {
		return fmt.Errorf("websnap: cannot run %s: %w", bin, err)
	}
	waitErr := x.Wait()
	x.Stderr.(*lineWriter).flush()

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
	if envelope.Error != nil && report && out != nil {
		if prev := lastJSONLine(stdout.Bytes()[:bytes.LastIndex(stdout.Bytes(), line)]); prev != nil {
			if err := json.Unmarshal(prev, out); err != nil {
				return fmt.Errorf("websnap: unexpected output: %w", err)
			}
			return nil
		}
	}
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

// stderrLine dispatches a progress line, or passes a diagnostic to Log and
// keeps it for error messages.
func (c *Client) stderrLine(line string, diag *tail) {
	if c.Progress != nil && strings.HasPrefix(line, `{"`) {
		var p Progress
		if json.Unmarshal([]byte(line), &p) == nil && p.Phase != "" {
			c.Progress(p)
			return
		}
	}
	if c.Log != nil {
		c.Log(line)
	}
	diag.add(line)
}

// lineWriter calls line for each complete line written to it. exec writes
// to it from one goroutine at a time.
type lineWriter struct {
	buf  []byte
	line func(string)
}

func (w *lineWriter) Write(p []byte) (int, error) {
	w.buf = append(w.buf, p...)
	for {
		i := bytes.IndexByte(w.buf, '\n')
		if i < 0 {
			break
		}
		w.line(strings.TrimRight(string(w.buf[:i]), "\r"))
		w.buf = w.buf[i+1:]
	}
	if len(w.buf) > 1<<20 {
		// An unterminated line this long is not progress; keep its end.
		w.buf = w.buf[len(w.buf)-1<<16:]
	}
	return len(p), nil
}

func (w *lineWriter) flush() {
	if len(w.buf) > 0 {
		w.line(strings.TrimRight(string(w.buf), "\r"))
		w.buf = nil
	}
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
