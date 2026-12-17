package main

import (
	"context"
	"crypto/tls"
	"io"
	"net"
	"net/netip"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/client/tailscale/apitype"
)

const (
	handshakeTimeout = 10 * time.Second
	whoisTimeout     = 2 * time.Second
	dialTimeout      = 5 * time.Second
)

type identifyFunc func(ctx context.Context, remoteAddr string) (node, login string)

func whoisIdentify(lc *local.Client) identifyFunc {
	return func(ctx context.Context, remoteAddr string) (string, string) {
		who, err := lc.WhoIs(ctx, remoteAddr)
		if err != nil {
			return "", ""
		}
		return identityFromWhoIs(who)
	}
}

func identityFromWhoIs(who *apitype.WhoIsResponse) (node, login string) {
	if who == nil {
		return "", ""
	}
	if n := who.Node; n != nil {
		node = n.ComputedName
		if node == "" && n.Hostinfo.Valid() {
			node = n.Hostinfo.Hostname()
		}
	}
	if who.UserProfile != nil {
		login = who.UserProfile.LoginName
	}
	return node, login
}

func peerIP(remoteAddr string) string {
	ap, err := netip.ParseAddrPort(remoteAddr)
	if err != nil {
		return ""
	}
	return ap.Addr().WithZone("").Unmap().String()
}

func handleConn(ctx context.Context, c net.Conn, identify identifyFunc, socket string) {
	defer c.Close()
	if tc, ok := c.(*tls.Conn); ok {
		hctx, cancel := context.WithTimeout(ctx, handshakeTimeout)
		err := tc.HandshakeContext(hctx)
		cancel()
		if err != nil {
			return
		}
	}
	remote := c.RemoteAddr().String()
	wctx, cancel := context.WithTimeout(ctx, whoisTimeout)
	node, login := identify(wctx, remote)
	cancel()

	d := net.Dialer{Timeout: dialTimeout}
	up, err := d.DialContext(ctx, "unix", socket)
	if err != nil {
		return
	}
	defer up.Close()
	if _, err := io.WriteString(up, Preamble(peerIP(remote), node, login)); err != nil {
		return
	}
	pipe(c, up)
}

type closeWriter interface {
	CloseWrite() error
}

func pipe(client, upstream net.Conn) {
	requestDone := make(chan struct{})
	go func() {
		relayRequest(client, upstream)
		close(requestDone)
	}()
	relayResponse(client, upstream)
	<-requestDone
}

func relayRequest(client, upstream net.Conn) {
	_, err := io.Copy(upstream, client)
	if cw, ok := upstream.(closeWriter); ok && err == nil {
		cw.CloseWrite()
		return
	}
	client.Close()
	upstream.Close()
}

func relayResponse(client, upstream net.Conn) {
	io.Copy(client, upstream)
	client.Close()
	upstream.Close()
}
