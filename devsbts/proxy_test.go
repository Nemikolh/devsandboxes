package main

import (
	"bufio"
	"context"
	"io"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"tailscale.com/client/tailscale/apitype"
	"tailscale.com/tailcfg"
)

func apitypeWhoIs(n *tailcfg.Node, login string) *apitype.WhoIsResponse {
	who := &apitype.WhoIsResponse{Node: n}
	if login != "" {
		who.UserProfile = &tailcfg.UserProfile{LoginName: login}
	}
	return who
}

func unixListener(t *testing.T) (net.Listener, string) {
	t.Helper()
	dir, err := os.MkdirTemp("", "devsbts")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "s")
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	return ln, path
}

func tcpPair(t *testing.T) (client, server net.Conn) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	accepted := make(chan net.Conn, 1)
	go func() {
		c, _ := ln.Accept()
		accepted <- c
	}()
	client, err = net.Dial("tcp", ln.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	server = <-accepted
	t.Cleanup(func() { client.Close(); server.Close() })
	return client, server
}

func TestHandleConnWritesPreambleThenRelays(t *testing.T) {
	ln, sock := unixListener(t)
	client, conn := tcpPair(t)
	var gotRemote string
	identify := func(ctx context.Context, remote string) (string, string) {
		gotRemote = remote
		if _, ok := ctx.Deadline(); !ok {
			t.Error("whois without a deadline")
		}
		return "sam phone", "sam@example.com"
	}
	done := make(chan struct{})
	go func() {
		handleConn(context.Background(), conn, identify, sock)
		close(done)
	}()

	up, err := ln.Accept()
	if err != nil {
		t.Fatal(err)
	}
	defer up.Close()
	r := bufio.NewReader(up)
	line, err := r.ReadString('\n')
	if err != nil {
		t.Fatal(err)
	}
	if want := "devsbts1 127.0.0.1 sam%20phone sam@example.com\n"; line != want {
		t.Errorf("preamble %q, want %q", line, want)
	}
	if gotRemote != conn.RemoteAddr().String() {
		t.Errorf("whois asked for %q", gotRemote)
	}

	if _, err := client.Write([]byte("GET / HTTP/1.1\r\n\r\n")); err != nil {
		t.Fatal(err)
	}
	client.(*net.TCPConn).CloseWrite()
	req, err := io.ReadAll(r)
	if err != nil || string(req) != "GET / HTTP/1.1\r\n\r\n" {
		t.Fatalf("upstream read %q, %v", req, err)
	}

	if _, err := up.Write([]byte("HTTP/1.1 200 OK\r\n\r\n")); err != nil {
		t.Fatalf("write after client half-close: %v", err)
	}
	up.(*net.UnixConn).CloseWrite()
	resp, err := io.ReadAll(client)
	if err != nil || string(resp) != "HTTP/1.1 200 OK\r\n\r\n" {
		t.Fatalf("client read %q, %v", resp, err)
	}
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("handleConn did not return after both sides closed")
	}
}

func TestPipeEndsWhenUpstreamCloses(t *testing.T) {
	ln, sock := unixListener(t)
	client, conn := tcpPair(t)
	upstream, err := net.Dial("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	serveWeb, err := ln.Accept()
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	go func() {
		pipe(conn, upstream)
		close(done)
	}()
	if _, err := serveWeb.Write([]byte("HTTP/1.1 200 OK\r\n\r\n")); err != nil {
		t.Fatal(err)
	}
	serveWeb.Close()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("pipe still waits on the idle client after upstream closed")
	}
	client.SetReadDeadline(time.Now().Add(5 * time.Second))
	resp, err := io.ReadAll(client)
	if err != nil || string(resp) != "HTTP/1.1 200 OK\r\n\r\n" {
		t.Errorf("client read %q, %v; want the response then EOF", resp, err)
	}
}

func TestHandleConnClosesWhenSocketMissing(t *testing.T) {
	client, conn := tcpPair(t)
	identify := func(context.Context, string) (string, string) { return "", "" }
	handleConn(context.Background(), conn, identify, filepath.Join(t.TempDir(), "absent"))
	client.SetReadDeadline(time.Now().Add(5 * time.Second))
	if n, err := client.Read(make([]byte, 1)); n != 0 || err != io.EOF {
		t.Errorf("client read %d, %v; want EOF", n, err)
	}
}

func TestHandleConnWithoutIdentity(t *testing.T) {
	ln, sock := unixListener(t)
	a, b := net.Pipe()
	defer a.Close()
	identify := func(context.Context, string) (string, string) { return "", "" }
	go handleConn(context.Background(), b, identify, sock)
	up, err := ln.Accept()
	if err != nil {
		t.Fatal(err)
	}
	defer up.Close()
	line, err := bufio.NewReader(up).ReadString('\n')
	if err != nil {
		t.Fatal(err)
	}
	if line != "devsbts1 - - -\n" {
		t.Errorf("preamble %q", line)
	}
}

func TestPeerIP(t *testing.T) {
	for in, want := range map[string]string{
		"100.101.0.7:51234":       "100.101.0.7",
		"[fd7a:115c:a1e0::1]:443": "fd7a:115c:a1e0::1",
		"[::ffff:100.64.0.1]:1":   "100.64.0.1",
		"[fe80::1%eth0]:1":        "fe80::1",
		"pipe":                    "",
	} {
		if got := peerIP(in); got != want {
			t.Errorf("peerIP(%q) = %q, want %q", in, got, want)
		}
	}
}
