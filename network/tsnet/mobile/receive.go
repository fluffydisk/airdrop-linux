package mobile

import (
	"fmt"
	"html/template"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"time"
)

var inboxPage = template.Must(template.New("inbox").Parse(`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Airdrop Android</title></head>
<body><main><h1>Airdrop on Android</h1>
<p>Choose a file up to 100 MiB to send to this phone.</p>
<form method="post" enctype="multipart/form-data" action="{{.Prefix}}upload">
<input type="file" name="file" required aria-label="File"><button>Send file</button></form>
<h2>Shared files</h2><ul>{{range .Files}}<li>{{.Name}} <a href="{{$.Prefix}}files/{{.Link}}">Download</a></li>{{else}}<li>No files yet</li>{{end}}</ul></main></body></html>`))

func LocalFiles(directory string) ([]File, error) {
	entries, err := os.ReadDir(directory)
	if err != nil {
		return nil, err
	}
	files := []File{}
	for _, entry := range entries {
		if !validName(entry.Name()) || !entry.Type().IsRegular() {
			continue
		}
		if info, err := entry.Info(); err == nil && info.Mode().IsRegular() {
			files = append(files, File{Name: entry.Name(), Size: info.Size()})
		}
	}
	return files, nil
}

func receiver(inbox, host, prefix string) *http.Server {
	mux := http.NewServeMux()
	mux.HandleFunc("GET "+prefix+"{$}", func(w http.ResponseWriter, _ *http.Request) {
		files, err := LocalFiles(inbox)
		if err != nil {
			http.Error(w, "The inbox could not be opened", http.StatusInternalServerError)
			return
		}
		type link struct{ Name, Link string }
		data := struct {
			Prefix string
			Files  []link
		}{Prefix: prefix}
		for _, file := range files {
			data.Files = append(data.Files, link{file.Name, url.PathEscape(file.Name)})
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_ = inboxPage.Execute(w, data)
	})
	mux.HandleFunc("GET "+prefix+"files/{name}", func(w http.ResponseWriter, r *http.Request) {
		name := r.PathValue("name")
		if !validName(name) {
			http.NotFound(w, r)
			return
		}
		file, err := os.Open(filepath.Join(inbox, name))
		if err != nil {
			http.NotFound(w, r)
			return
		}
		defer file.Close()
		info, err := file.Stat()
		if err != nil || !info.Mode().IsRegular() {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Disposition", "attachment; filename*=UTF-8''"+url.PathEscape(name))
		http.ServeContent(w, r, name, info.ModTime(), file)
	})
	mux.HandleFunc("POST "+prefix+"upload", func(w http.ResponseWriter, r *http.Request) {
		origin := r.Header.Get("Origin")
		if origin != "" && origin != "http://"+host {
			http.Error(w, "Wrong workspace origin", http.StatusForbidden)
			return
		}
		r.Body = http.MaxBytesReader(w, r.Body, UploadLimit+16*1024)
		form, err := r.MultipartReader()
		if err != nil {
			http.Error(w, "Expected one file", http.StatusBadRequest)
			return
		}
		part, err := form.NextPart()
		if err != nil || part.FormName() != "file" || !validName(part.FileName()) {
			http.Error(w, "Expected one file with a valid name", http.StatusBadRequest)
			return
		}
		file, err := os.CreateTemp(inbox, ".upload-*")
		if err != nil {
			http.Error(w, "Could not open phone storage", http.StatusInternalServerError)
			return
		}
		defer os.Remove(file.Name())
		defer file.Close()
		n, err := io.Copy(file, io.LimitReader(part, UploadLimit+1))
		if err != nil || n > UploadLimit {
			http.Error(w, "The upload exceeded the supported size or ended early", http.StatusRequestEntityTooLarge)
			return
		}
		if _, err := form.NextPart(); err != io.EOF {
			http.Error(w, "Send one file at a time", http.StatusBadRequest)
			return
		}
		name := part.FileName()
		if err := file.Sync(); err != nil {
			http.Error(w, "Could not save the upload", http.StatusInternalServerError)
			return
		}
		if err := file.Close(); err != nil {
			http.Error(w, "Could not save the upload", http.StatusInternalServerError)
			return
		}
		if _, err := publish(file.Name(), inbox, name); err != nil {
			http.Error(w, "Could not save the upload", http.StatusInternalServerError)
			return
		}
		http.Redirect(w, r, prefix+"?saved=file", http.StatusSeeOther)
	})
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Host != host {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("Referrer-Policy", "same-origin")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Content-Security-Policy", "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
		mux.ServeHTTP(w, r)
	})
	return &http.Server{Handler: handler, ReadHeaderTimeout: 10 * time.Second, ReadTimeout: 15 * time.Minute,
		WriteTimeout: 15 * time.Minute, IdleTimeout: 45 * time.Second, MaxHeaderBytes: 32 << 10}
}

func shareHost(ips []net.IP) string {
	for _, ip := range ips {
		if v4 := ip.To4(); v4 != nil {
			return v4.String()
		}
	}
	if len(ips) != 0 {
		return fmt.Sprintf("[%s]", ips[0])
	}
	return ""
}
