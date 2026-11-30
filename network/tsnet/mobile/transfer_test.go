package mobile

import (
	"bufio"
	"context"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestWorkspaceLinks(t *testing.T) {
	const token = "/0123456789abcdef0123456789abcdef"
	for _, host := range []string{
		"http://100.64.10.1", "http://[fd7a:115c:a1e0::3]", "https://airdrop-example.tail123.ts.net",
	} {
		if u, err := ParseWorkspace(host + token); err != nil || u.Path != token+"/" {
			t.Fatalf("parsing %s: %v %v", host, u, err)
		}
	}
	for _, link := range []string{
		"http://127.0.0.1" + token, "http://100.64.1.1:8080" + token, "https://example.net" + token,
		"https://airdrop-example.tail123.ts.net" + token + "?a=2", "http://100.64.1.1/not-a-workspace",
	} {
		if _, err := ParseWorkspace(link); err == nil {
			t.Fatalf("unexpectedly accepted %q", link)
		}
	}
}

func exchange(t *testing.T, client *Client, workspace *url.URL, inbox string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	name := "görsel + 日本😀.bin"
	source := filepath.Join(t.TempDir(), "source")
	payload := strings.Repeat("binary content\x00\xff", 8192)
	if err := os.WriteFile(source, []byte(payload), 0600); err != nil {
		t.Fatal(err)
	}
	if err := client.Upload(ctx, workspace, name, source); err != nil {
		t.Fatalf("upload: %v", err)
	}
	files, err := client.List(ctx, workspace)
	if err != nil || len(files) != 1 || files[0].Name != name {
		t.Fatalf("listing: %v %v", files, err)
	}
	for _, expected := range []string{name, "görsel + 日本😀 (1).bin"} {
		saved, err := client.Download(ctx, workspace, name, inbox)
		if err != nil || saved != expected {
			t.Fatalf("download: %s %v", saved, err)
		}
		actual, err := os.ReadFile(filepath.Join(inbox, saved))
		if err != nil || string(actual) != payload {
			t.Fatalf("file %s did not round trip: %v", saved, err)
		}
	}
}

func TestAndroidWorkspaceRoundTrip(t *testing.T) {
	const host = "100.101.102.103"
	const prefix = "/0123456789abcdef0123456789abcdef/"
	share := receiver(t.TempDir(), host, prefix)
	server := httptest.NewServer(share.Handler)
	t.Cleanup(server.Close)
	client := NewClient(func(ctx context.Context, network, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, server.Listener.Addr().String())
	})
	t.Cleanup(client.http.CloseIdleConnections)
	workspace, _ := url.Parse("http://" + host + prefix)
	exchange(t, client, workspace, t.TempDir())

	request := httptest.NewRequest(http.MethodGet, "http://"+host+"/", nil)
	response := httptest.NewRecorder()
	share.Handler.ServeHTTP(response, request)
	if response.Code != http.StatusNotFound {
		t.Fatalf("the inbox should require its share link, got HTTP %d", response.Code)
	}
}

func TestLinuxWorkspaceRoundTrip(t *testing.T) {
	binary := os.Getenv("AIRDROP_ANDROID_TEST_DESKTOP")
	if binary == "" {
		t.Skip("set AIRDROP_ANDROID_TEST_DESKTOP to the Rust workspace binary")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	command := exec.CommandContext(ctx, binary, t.TempDir(), "127.0.0.1:0")
	stdout, err := command.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := command.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		cancel()
		_ = command.Wait()
	}()
	scanner := bufio.NewScanner(stdout)
	if !scanner.Scan() {
		t.Fatal("Rust workspace did not report a listen address")
	}
	link := strings.TrimPrefix(scanner.Text(), "Open ")
	workspace, err := url.Parse(link)
	if err != nil || workspace.Hostname() != "127.0.0.1" {
		t.Fatal(fmt.Errorf("Rust workspace returned an invalid URL: %q", link))
	}
	client := NewClient((&net.Dialer{}).DialContext)
	defer client.http.CloseIdleConnections()
	exchange(t, client, workspace, t.TempDir())
}
