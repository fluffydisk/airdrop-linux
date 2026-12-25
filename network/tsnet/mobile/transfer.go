package mobile

import (
	"context"
	"errors"
	"fmt"
	"io"
	"mime/multipart"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	"golang.org/x/net/html"
)

const UploadLimit = 100 << 20
const DownloadLimit = 1 << 30

var (
	workspacePath = regexp.MustCompile(`^/[a-f0-9]{32}/?$`)
	tailnetV4     = netip.MustParsePrefix("100.64.0.0/10")
	tailnetV6     = netip.MustParsePrefix("fd7a:115c:a1e0::/48")
	tailnetDomain = regexp.MustCompile(`^[a-z0-9-]+(?:\.[a-z0-9-]+)+\.ts\.net$`)
)

type File struct {
	Name string `json:"name"`
	Size int64  `json:"size,omitempty"`
}

type Client struct {
	http *http.Client
}

func NewClient(dial func(context.Context, string, string) (net.Conn, error)) *Client {
	return &Client{http: &http.Client{
		Transport: &http.Transport{DialContext: dial, TLSHandshakeTimeout: 10 * time.Second,
			ResponseHeaderTimeout: 30 * time.Second, IdleConnTimeout: 30 * time.Second},
		Timeout:       15 * time.Minute,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}}
}

func ParseWorkspace(raw string) (*url.URL, error) {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil || u.Opaque != "" || u.User != nil || u.RawQuery != "" || u.ForceQuery ||
		u.Fragment != "" || u.RawPath != "" || u.Port() != "" || !workspacePath.MatchString(u.Path) {
		return nil, errors.New("Paste a complete Airdrop workspace link")
	}
	host := u.Hostname()
	switch u.Scheme {
	case "http":
		addr, err := netip.ParseAddr(host)
		if err != nil || addr.Zone() != "" || !tailnetV4.Contains(addr) && !tailnetV6.Contains(addr) {
			return nil, errors.New("The direct IP link must use a Tailscale address")
		}
		u.Host = addr.String()
		if addr.Is6() {
			u.Host = "[" + u.Host + "]"
		}
	case "https":
		host = strings.ToLower(host)
		if len(host) > 253 || !tailnetDomain.MatchString(host) {
			return nil, errors.New("Use the workspace's .ts.net HTTPS link")
		}
		u.Host = host
	default:
		return nil, errors.New("The workspace link must use HTTPS or a direct Tailscale IP")
	}
	if !strings.HasSuffix(u.Path, "/") {
		u.Path += "/"
	}
	return u, nil
}

func validName(name string) bool {
	return name != "" && name != "ui" && !strings.HasPrefix(name, ".") &&
		len(name) <= 240 && utf8.ValidString(name) && !strings.ContainsAny(name, "/\\") &&
		strings.IndexFunc(name, func(r rune) bool { return r < 32 || r == 127 }) == -1
}

func (c *Client) List(ctx context.Context, workspace *url.URL) ([]File, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, workspace.String(), nil)
	if err != nil {
		return nil, err
	}
	res, err := c.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer res.Body.Close()
	if res.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("Workspace returned HTTP %d", res.StatusCode)
	}
	return listPage(io.LimitReader(res.Body, 2<<20), workspace.Path)
}

func listPage(page io.Reader, prefix string) ([]File, error) {
	tree, err := html.Parse(page)
	if err != nil {
		return nil, err
	}
	names := make(map[string]bool)
	files := []File{}
	foundUpload := false
	for node := range tree.Descendants() {
		if node.Type != html.ElementNode {
			continue
		}
		for _, attribute := range node.Attr {
			if node.Data == "form" && attribute.Key == "action" && attribute.Val == prefix+"upload" {
				foundUpload = true
			}
			if node.Data != "a" || attribute.Key != "href" || !strings.HasPrefix(attribute.Val, prefix+"files/") {
				continue
			}
			link, err := url.Parse(attribute.Val)
			if err != nil || link.RawQuery != "" || link.Fragment != "" {
				continue
			}
			name := strings.TrimPrefix(link.Path, prefix+"files/")
			if validName(name) && !names[name] {
				names[name] = true
				files = append(files, File{Name: name})
			}
		}
	}
	if !foundUpload {
		return nil, errors.New("This link did not return an Airdrop workspace")
	}
	return files, nil
}

func (c *Client) Upload(ctx context.Context, workspace *url.URL, name, path string) error {
	if !validName(name) {
		return errors.New("Choose a supported file name")
	}
	source, err := os.Open(path)
	if err != nil {
		return err
	}
	defer source.Close()
	meta, err := source.Stat()
	if err != nil || !meta.Mode().IsRegular() || meta.Size() > UploadLimit {
		return errors.New("Choose a file of at most 100 MiB")
	}

	reader, writer := io.Pipe()
	defer reader.Close()
	form := multipart.NewWriter(writer)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, workspace.String()+"upload", reader)
	if err != nil {
		writer.Close()
		return err
	}
	req.Header.Set("Content-Type", form.FormDataContentType())
	req.Header.Set("Origin", workspace.Scheme+"://"+workspace.Host)
	produced := make(chan error, 1)
	go func() {
		part, err := form.CreateFormFile("file", name)
		if err == nil {
			_, err = io.Copy(part, source)
		}
		if err == nil {
			err = form.Close()
		}
		_ = writer.CloseWithError(err)
		produced <- err
	}()
	res, requestErr := c.http.Do(req)
	_ = reader.Close()
	copyErr := <-produced
	if requestErr != nil {
		return requestErr
	}
	defer res.Body.Close()
	// Both versions return the workspace URL after a successfully committed upload.
	expected := workspace.Path + "?saved=file"
	if res.StatusCode != http.StatusSeeOther || res.Header.Get("Location") != expected {
		return fmt.Errorf("The workspace rejected the upload (HTTP %d)", res.StatusCode)
	}
	return copyErr
}

func (c *Client) Download(ctx context.Context, workspace *url.URL, name, inbox string) (string, error) {
	if !validName(name) {
		return "", errors.New("The workspace returned an invalid file name")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, workspace.String()+"files/"+url.PathEscape(name), nil)
	if err != nil {
		return "", err
	}
	res, err := c.http.Do(req)
	if err != nil {
		return "", err
	}
	defer res.Body.Close()
	if res.StatusCode != http.StatusOK {
		return "", fmt.Errorf("The workspace refused the download (HTTP %d)", res.StatusCode)
	}
	return save(inbox, name, res.Body, DownloadLimit)
}

// The temporary file and destination are on the same filesystem.
// link publishes the completed file atomically and preserves any existing copy.
func save(directory, name string, source io.Reader, limit int64) (string, error) {
	if !validName(name) {
		return "", errors.New("Invalid file name")
	}
	temp, err := os.CreateTemp(directory, ".transfer-*")
	if err != nil {
		return "", err
	}
	defer os.Remove(temp.Name())
	defer temp.Close()
	n, err := io.Copy(temp, io.LimitReader(source, limit+1))
	if err != nil {
		return "", err
	}
	if n > limit {
		return "", errors.New("The file exceeds the transfer size limit")
	}
	if err := temp.Sync(); err != nil {
		return "", err
	}
	if err := temp.Close(); err != nil {
		return "", err
	}
	return publish(temp.Name(), directory, name)
}

func publish(temporary, directory, name string) (string, error) {
	ext := filepath.Ext(name)
	for i := 0; i < 1000; i++ {
		candidate := name
		if i != 0 {
			suffix := fmt.Sprintf(" (%d)", i)
			stem := strings.TrimSuffix(name, ext)
			candidate = stem + suffix + ext
			for len(candidate) > 240 && stem != "" {
				_, size := utf8.DecodeLastRuneInString(stem)
				stem = stem[:len(stem)-size]
				candidate = stem + suffix + ext
			}
			if !validName(candidate) {
				return "", errors.New("The duplicate file name is too long")
			}
		}
		err := os.Link(temporary, filepath.Join(directory, candidate))
		if err == nil {
			return candidate, nil
		}
		if !errors.Is(err, os.ErrExist) {
			return "", err
		}
	}
	return "", errors.New("Too many files with the same name")
}
