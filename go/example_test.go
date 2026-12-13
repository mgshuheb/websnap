package websnap_test

import (
	"context"
	"errors"
	"fmt"
	"log"
	"os"
	"os/signal"
	"time"

	"github.com/mgshuheb/websnap/go"
)

// Publish a signed release to object storage.
func ExampleClient_Push() {
	ctx := context.Background()
	ws := &websnap.Client{Env: []string{"AWS_REGION=eu-west-1"}}
	snap, err := ws.Pack(ctx, "dist", &websnap.PackOptions{Name: "production", SigningKey: "release.key"})
	if err != nil {
		log.Fatal(err)
	}
	r, err := ws.Push(ctx, "production", "s3://releases/shop", nil)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("%s: %d bytes sent, %d reused\n", snap.Snapshot, r.PayloadBytes, r.ReusedBytes)
}

// Keep a server's release root at the production reference until
// interrupted.
func ExampleClient_Follow() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt)
	defer stop()
	var ws websnap.Client
	opts := &websnap.SyncOptions{TrustOptions: websnap.TrustOptions{
		TrustedKeys:      []string{"ed25519:0f3a..."},
		RequireSignature: true,
	}}
	err := ws.Follow(ctx, "s3://releases/shop", "production", "/srv/shop", 30*time.Second, opts,
		func(r *websnap.SyncResult) { log.Printf("now serving %s", r.Snapshot) })
	if err != nil {
		log.Fatal(err)
	}
}

// Errors carry a stable kind.
func ExampleError() {
	var ws websnap.Client
	_, err := ws.Verify(context.Background(), "production", &websnap.TrustOptions{
		TrustedKeys: []string{"ed25519:0f3a..."}, RequireSignature: true,
	})
	switch {
	case errors.Is(err, websnap.ErrAuthentication):
		log.Fatal("not signed by a trusted key")
	case errors.Is(err, websnap.ErrIntegrity):
		log.Fatal("the store is corrupt")
	case err != nil:
		log.Fatal(err)
	}
}
