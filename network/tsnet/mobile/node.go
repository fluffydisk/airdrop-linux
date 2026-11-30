package mobile

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"tailscale.com/net/netns"
	"tailscale.com/tsnet"
)

type Status struct {
	State string `json:"state"`
	Auth  string `json:"auth,omitempty"`
	Share string `json:"share,omitempty"`
}

type Node struct {
	server *tsnet.Server
	client *Client
	inbox  string
	ctx    context.Context
	cancel context.CancelFunc
	done   chan struct{}

	mu             sync.Mutex
	state          Status
	host           string
	receiver       *http.Server
	networkChanged chan struct{}
}

var stateLock sync.Mutex

func Start(root string) (*Node, error) {
	if !filepath.IsAbs(root) {
		return nil, errors.New("The application storage is unavailable")
	}
	stateLock.Lock()
	defer stateLock.Unlock()

	inbox := filepath.Join(root, "inbox")
	state := filepath.Join(root, "tailnet")
	for _, path := range []string{inbox, state} {
		if err := os.MkdirAll(path, 0700); err != nil {
			return nil, err
		}
	}
	hostPath := filepath.Join(root, "hostname")
	hostname, err := os.ReadFile(hostPath)
	if errors.Is(err, os.ErrNotExist) {
		hostname = []byte("airdrop-android-" + token()[:8])
		err = os.WriteFile(hostPath, hostname, 0600)
	}
	if err != nil {
		return nil, err
	}

	netns.SetEnabled(false)
	log.SetOutput(io.Discard)
	quiet := func(string, ...any) {}
	server := &tsnet.Server{Dir: state, Hostname: string(hostname), Logf: quiet, UserLogf: quiet}
	ctx, cancel := context.WithCancel(context.Background())
	node := &Node{server: server, inbox: inbox, ctx: ctx,
		cancel: cancel, done: make(chan struct{}), state: Status{State: "Starting"},
		networkChanged: make(chan struct{}, 1)}
	node.client = NewClient(node.dialPeer)
	go node.run()
	return node, nil
}

func (n *Node) dialPeer(ctx context.Context, network, address string) (net.Conn, error) {
	if n.Status().State != "Running" {
		return nil, errors.New("Connect to your tailnet first")
	}
	dialer, ok := n.server.Sys().Dialer.GetOK()
	if !ok {
		return nil, errors.New("Tailscale is still connecting")
	}
	peer, routed, err := dialer.UserDialPlan(ctx, network, address)
	if err != nil {
		return nil, err
	}
	if !routed || !tailnetV4.Contains(peer.Addr()) && !tailnetV6.Contains(peer.Addr()) {
		return nil, errors.New("That workspace is outside your tailnet")
	}
	return dialer.UserDial(ctx, network, peer.String())
}

func token() string {
	bytes := make([]byte, 16)
	_, _ = rand.Read(bytes)
	return hex.EncodeToString(bytes)
}

func (n *Node) run() {
	defer close(n.done)
	defer n.server.Close()
	defer n.client.http.CloseIdleConnections()
	defer n.StopReceiving()
	client, err := n.server.LocalClient()
	if err != nil {
		n.setStatus("Error", "", "")
		return
	}
	requestedLogin := false
	timer := time.NewTicker(1200 * time.Millisecond)
	defer timer.Stop()
	for {
		ctx, cancel := context.WithTimeout(n.ctx, 5*time.Second)
		status, err := client.Status(ctx)
		if err == nil {
			if status.BackendState == "Running" {
				requestedLogin = false
			}
			if status.BackendState == "NeedsLogin" && status.AuthURL == "" && !requestedLogin {
				requestedLogin = client.StartLoginInteractive(ctx) == nil
			}
			ips := make([]net.IP, 0, len(status.TailscaleIPs))
			for _, ip := range status.TailscaleIPs {
				ips = append(ips, ip.AsSlice())
			}
			n.setStatus(status.BackendState, validAuth(status.AuthURL), shareHost(ips))
		} else if n.ctx.Err() == nil {
			n.setStatus("Connecting", "", "")
		}
		cancel()
		select {
		case <-timer.C:
		case <-n.networkChanged:
			if sys := n.server.Sys(); sys != nil {
				if mon, ok := sys.NetMon.GetOK(); ok {
					mon.InjectEvent()
				}
			}
		case <-n.ctx.Done():
			n.setStatus("Stopped", "", "")
			return
		}
	}
}

func validAuth(raw string) string {
	link, err := url.Parse(raw)
	if err != nil || link.Scheme != "https" || link.Host != "login.tailscale.com" || link.User != nil {
		return ""
	}
	return raw
}

func (n *Node) setStatus(state, auth, host string) {
	n.mu.Lock()
	defer n.mu.Unlock()
	if state != "Running" || n.host != host {
		_ = n.stopReceiving()
	}
	n.host = host
	n.state.State, n.state.Auth = state, auth
}

func (n *Node) Status() Status {
	n.mu.Lock()
	defer n.mu.Unlock()
	return n.state
}

func (n *Node) NetworkChanged() {
	select {
	case n.networkChanged <- struct{}{}:
	default:
	}
}

func (n *Node) Close() {
	n.cancel()
	<-n.done
}

func (n *Node) Receive() (string, error) {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.state.State != "Running" || n.host == "" {
		return "", errors.New("Connect to your tailnet first")
	}
	if n.receiver != nil {
		return n.state.Share, nil
	}
	listener, err := n.server.Listen("tcp", ":80")
	if err != nil {
		return "", errors.New("Could not open the phone workspace")
	}
	prefix := "/" + token() + "/"
	srv := receiver(n.inbox, n.host, prefix)
	n.receiver = srv
	n.state.Share = "http://" + n.host + prefix
	go func() {
		_ = srv.Serve(listener)
		n.mu.Lock()
		defer n.mu.Unlock()
		if n.receiver == srv {
			n.receiver = nil
			n.state.Share = ""
		}
	}()
	return n.state.Share, nil
}

func (n *Node) stopReceiving() error {
	server := n.receiver
	n.receiver = nil
	n.state.Share = ""
	if server != nil {
		return server.Close()
	}
	return nil
}

func (n *Node) StopReceiving() error {
	n.mu.Lock()
	defer n.mu.Unlock()
	return n.stopReceiving()
}

func (n *Node) Inbox() string { return n.inbox }

func (n *Node) workspace(link string) (*url.URL, error) {
	if !strings.EqualFold(n.Status().State, "Running") {
		return nil, errors.New("Connect to your tailnet first")
	}
	return ParseWorkspace(link)
}

func (n *Node) List(link string) ([]File, error) {
	workspace, err := n.workspace(link)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(n.ctx, 25*time.Second)
	defer cancel()
	return n.client.List(ctx, workspace)
}

func (n *Node) Upload(link, name, path string) error {
	workspace, err := n.workspace(link)
	if err != nil {
		return err
	}
	return n.client.Upload(n.ctx, workspace, name, path)
}

func (n *Node) Download(link, name string) (string, error) {
	workspace, err := n.workspace(link)
	if err != nil {
		return "", err
	}
	return n.client.Download(n.ctx, workspace, name, n.inbox)
}
