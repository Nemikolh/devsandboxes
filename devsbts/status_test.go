package main

import (
	"bytes"
	"net/netip"
	"testing"

	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tailcfg"
)

func status(state string, certs bool, dns string, ips ...string) *ipnstate.Status {
	st := &ipnstate.Status{
		BackendState:   state,
		CurrentTailnet: &ipnstate.TailnetStatus{MagicDNSEnabled: true},
		Self:           &ipnstate.PeerStatus{DNSName: dns},
	}
	if certs {
		st.CertDomains = []string{dns}
	}
	for _, ip := range ips {
		st.TailscaleIPs = append(st.TailscaleIPs, netip.MustParseAddr(ip))
	}
	return st
}

func TestStatusLine(t *testing.T) {
	noMagicDNS := status("Running", true, "n.ts.net.", "100.64.0.1")
	noMagicDNS.CurrentTailnet.MagicDNSEnabled = false
	withAuthURL := status("NeedsLogin", false, "")
	withAuthURL.AuthURL = "https://login.tailscale.com/a/status"
	cases := []struct {
		name   string
		st     *ipnstate.Status
		browse string
		want   string
	}{
		{"no state", status("NoState", false, ""), "", "connecting"},
		{"starting", status("Starting", false, ""), "", "connecting"},
		{"login, no url yet", status("NeedsLogin", false, ""), "", "connecting"},
		{"login from bus", status("NeedsLogin", false, ""), "https://login.tailscale.com/a/bus", "needs-login https://login.tailscale.com/a/bus"},
		{"login from status", withAuthURL, "https://login.tailscale.com/a/bus", "needs-login https://login.tailscale.com/a/status"},
		{"machine auth", status("NeedsMachineAuth", false, ""), "", "connecting"},
		{"certs off", status("Running", false, "n.ts.net.", "100.64.0.1"), "", "certs-off"},
		{"magicdns off", noMagicDNS, "", "certs-off"},
		{"no ipv4 yet", status("Running", true, "n.ts.net.", "fd7a:115c:a1e0::1"), "", "connecting"},
		{"ready", status("Running", true, "devsandbox-mac.tail1.ts.net.", "fd7a:115c:a1e0::1", "100.101.0.7"), "", "ready devsandbox-mac.tail1.ts.net 100.101.0.7"},
	}
	for _, c := range cases {
		v := viewFromStatus(c.st, c.browse)
		if got := StatusLine(v); got != c.want {
			t.Errorf("%s: %q, want %q", c.name, got, c.want)
		}
		if v.ready() != (c.name == "ready") {
			t.Errorf("%s: ready() = %v", c.name, v.ready())
		}
	}
}

func TestStatusWriterDedups(t *testing.T) {
	var buf bytes.Buffer
	w := newStatusWriter(&buf)
	for _, l := range []string{"connecting", "connecting", "needs-login u", "needs-login u", "connecting", "ready a 1", "ready a 1"} {
		if err := w.emit(l); err != nil {
			t.Fatal(err)
		}
	}
	want := "connecting\nneeds-login u\nconnecting\nready a 1\n"
	if buf.String() != want {
		t.Errorf("got %q, want %q", buf.String(), want)
	}
}

func TestIdentityFromWhoIs(t *testing.T) {
	if n, l := identityFromWhoIs(nil); n != "" || l != "" {
		t.Errorf("nil: %q %q", n, l)
	}
	who := apitypeWhoIs(&tailcfg.Node{ComputedName: "sam-phone", Hostinfo: (&tailcfg.Hostinfo{Hostname: "iPhone"}).View()}, "sam@example.com")
	if n, l := identityFromWhoIs(who); n != "sam-phone" || l != "sam@example.com" {
		t.Errorf("computed name: %q %q", n, l)
	}
	who = apitypeWhoIs(&tailcfg.Node{Hostinfo: (&tailcfg.Hostinfo{Hostname: "iPhone"}).View()}, "")
	if n, l := identityFromWhoIs(who); n != "iPhone" || l != "" {
		t.Errorf("hostinfo fallback: %q %q", n, l)
	}
}

func TestLoginStarter(t *testing.T) {
	needs := nodeView{state: "NeedsLogin"}
	withURL := nodeView{state: "NeedsLogin", authURL: "https://login.tailscale.com/a/x"}
	running := nodeView{state: "Running"}

	l := newLoginStarter(false)
	if l.shouldStart(needs) || l.shouldStart(withURL) || l.shouldStart(needs) {
		t.Error("first episode: login started over tsnet's own")
	}
	if l.shouldStart(running) {
		t.Error("login started while running")
	}
	if !l.shouldStart(needs) {
		t.Error("key expiry after running: no login started")
	}
	if l.shouldStart(needs) || l.shouldStart(withURL) || l.shouldStart(needs) {
		t.Error("login started twice in one episode")
	}

	l = newLoginStarter(false)
	l.shouldStart(running)
	if l.shouldStart(withURL) {
		t.Error("login started while one has its URL")
	}
	l.shouldStart(needs)
	l.failed()
	if !l.shouldStart(needs) {
		t.Error("no retry after a failed start")
	}

	l = newLoginStarter(true)
	for _, v := range []nodeView{needs, running, needs} {
		if l.shouldStart(v) {
			t.Errorf("login started with an auth key (%s)", v.state)
		}
	}
}
