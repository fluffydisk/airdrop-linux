package main

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/netip"
	"net/url"
	"strings"
	"time"
)

type workspaceNode interface {
	Listen(string, string) (net.Listener, error)
	ListenTLS(string, string) (net.Listener, error)
	Dial(context.Context, string, string) (net.Conn, error)
}

type workspaceRoute struct {
	origin string
	server *http.Server
	done   chan struct{}
}

type workspaceRoutes struct {
	node   workspaceNode
	target *url.URL
	token  string
	direct workspaceRoute
	secure workspaceRoute
}

func (w *workspaceRoutes) close() {
	w.direct.close()
	w.secure.close()
}

func (route *workspaceRoute) close() {
	if route.server != nil {
		_ = route.server.Close()
	}
	*route = workspaceRoute{}
}

func directHost(addresses []netip.Addr) string {
	var v6 netip.Addr
	for _, address := range addresses {
		if address.Is4() {
			return address.String()
		}
		if address.Is6() && !v6.IsValid() {
			v6 = address
		}
	}
	if v6.IsValid() {
		return "[" + v6.String() + "]"
	}
	return ""
}

func (w *workspaceRoutes) update(route *workspaceRoute, origin string, listen func(string, string) (net.Listener, error), port string) {
	if route.origin != origin {
		route.close()
	}
	if route.server != nil {
		select {
		case <-route.done:
			route.close()
		default:
			return
		}
	}
	if origin == "" {
		return
	}
	listener, err := listen("tcp", ":"+port)
	if err != nil {
		return
	}
	proxy := &httputil.ReverseProxy{
		Rewrite: func(req *httputil.ProxyRequest) {
			req.SetURL(w.target)
			req.Out.Host = req.In.Host
			req.Out.Header.Set("X-Airdrop-Tailnet-Proxy", w.token)
		},
	}
	server := &http.Server{Handler: proxy, ReadHeaderTimeout: 10 * time.Second}
	done := make(chan struct{})
	*route = workspaceRoute{origin: origin, server: server, done: done}
	go func() {
		defer close(done)
		_ = server.Serve(listener)
	}()
}

func (w *workspaceRoutes) check(ctx context.Context, domains []string, addresses []netip.Addr) event {
	host := directHost(addresses)
	var direct, secure string
	if host != "" {
		direct = "http://" + host
	}
	if len(domains) > 0 {
		if domain := strings.TrimSuffix(domains[0], "."); strings.HasSuffix(domain, ".ts.net") {
			secure = "https://" + domain
		}
	}
	w.update(&w.direct, direct, w.node.Listen, "80")
	w.update(&w.secure, secure, w.node.ListenTLS, "443")

	type result struct {
		secure bool
		origin string
	}
	results := make(chan result, 2)
	probe := func(route workspaceRoute, secure bool) {
		go func() {
			origin := ""
			if route.server != nil && w.probe(ctx, route.origin, host) {
				origin = route.origin
			}
			results <- result{secure: secure, origin: origin}
		}()
	}
	probe(w.direct, false)
	probe(w.secure, true)
	report := event{State: "checking-https", Message: "No workspace link has passed the local tailnet check yet."}
	for range 2 {
		result := <-results
		if result.secure {
			report.Origin = result.origin
		} else {
			report.DirectOrigin = result.origin
		}
	}
	if report.Origin == "" {
		report.Origin = report.DirectOrigin
	}
	if report.Origin != "" {
		report.State = "connected"
		report.Ready = true
		report.Message = "The local tailnet check passed. Other devices must also have tailnet access to this node."
	}
	return report
}

func (w *workspaceRoutes) probe(ctx context.Context, origin, host string) bool {
	transport := &http.Transport{
		TLSHandshakeTimeout: 5 * time.Second,
		DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			// Use the assigned IP for the self-check. TLS still verifies the
			// advertised hostname, even if the system resolver has no MagicDNS.
			if host != "" {
				_, port, err := net.SplitHostPort(address)
				if err != nil {
					return nil, err
				}
				address = host + ":" + port
			}
			return w.node.Dial(ctx, network, address)
		},
	}
	defer transport.CloseIdleConnections()
	client := &http.Client{Transport: transport, Timeout: 5 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	req, err := http.NewRequestWithContext(ctx, "GET", origin+"/health", nil)
	if err != nil {
		return false
	}
	req.Header.Set("Authorization", "Bearer "+w.token)
	response, err := client.Do(req)
	if err != nil {
		return false
	}
	defer response.Body.Close()
	var health struct{ Ready bool }
	return response.StatusCode == http.StatusOK &&
		json.NewDecoder(io.LimitReader(response.Body, 4096)).Decode(&health) == nil && health.Ready
}
