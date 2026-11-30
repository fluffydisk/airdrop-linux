package main

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"testing"
	"time"

	"tailscale.com/derp/derpserver"
	"tailscale.com/net/netns"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

type unavailableTLS struct{ *tsnet.Server }

func (unavailableTLS) ListenTLS(string, string) (net.Listener, error) {
	return nil, fmt.Errorf("HTTPS is temporarily unavailable")
}

func TestSeparateTailnetPeerCanUseDirectWorkspaceLink(t *testing.T) {
	netns.SetEnabled(false)
	t.Cleanup(func() { netns.SetEnabled(true) })
	relay := derpserver.New(key.NewNode(), logger.Discard)
	t.Cleanup(func() { _ = relay.Close() })
	relayHTTP := httptest.NewTLSServer(derpserver.Handler(relay))
	t.Cleanup(relayHTTP.Close)
	control := &testcontrol.Server{DERPMap: &tailcfg.DERPMap{
		Regions: map[tailcfg.DERPRegionID]*tailcfg.DERPRegion{1: {
			RegionID: 1, RegionCode: "test",
			Nodes: []*tailcfg.DERPNode{{
				Name: "test", RegionID: 1, HostName: "127.0.0.1", IPv4: "127.0.0.1", IPv6: "none",
				STUNPort: -1, DERPPort: relayHTTP.Listener.Addr().(*net.TCPAddr).Port, InsecureForTests: true,
			}},
		}},
	}}
	control.HTTPTestServer = httptest.NewServer(control)
	t.Cleanup(control.HTTPTestServer.Close)
	node := func(name string) *tsnet.Server {
		server := &tsnet.Server{Dir: t.TempDir(), Hostname: name, ControlURL: control.HTTPTestServer.URL, Ephemeral: true, Logf: logger.Discard, UserLogf: logger.Discard}
		t.Cleanup(func() { _ = server.Close() })
		return server
	}
	host, peer := node("airdrop"), node("phone")
	status, err := host.Up(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	if _, err := peer.Up(t.Context()); err != nil {
		t.Fatal(err)
	}
	backend := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("X-Airdrop-Tailnet-Proxy") != "test-token" {
			w.WriteHeader(http.StatusForbidden)
			return
		}
		if r.URL.Path == "/health" && r.Header.Get("Authorization") == "Bearer test-token" {
			_, _ = io.WriteString(w, `{"ready":true}`)
		} else if r.URL.Path == "/example-workspace/files/test.txt" {
			_, _ = io.WriteString(w, "file from workspace")
		} else {
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	t.Cleanup(backend.Close)
	target, _ := url.Parse(backend.URL)
	routes := workspaceRoutes{node: unavailableTLS{host}, target: target, token: "test-token"}
	t.Cleanup(routes.close)
	report := routes.check(t.Context(), []string{"airdrop.example.ts.net"}, status.TailscaleIPs)
	if !report.Ready || report.Origin == "" || report.Origin != report.DirectOrigin {
		t.Fatalf("direct workspace link not reported: %+v", report)
	}
	transport := &http.Transport{DialContext: peer.Dial}
	t.Cleanup(transport.CloseIdleConnections)
	client := http.Client{Transport: transport, Timeout: 15 * time.Second}
	response, err := client.Get(report.DirectOrigin + "/example-workspace/files/test.txt")
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	body, err := io.ReadAll(response.Body)
	if err != nil || response.StatusCode != http.StatusOK || string(body) != "file from workspace" {
		t.Fatalf("unexpected response %d %q %v", response.StatusCode, body, err)
	}
}
