package main

import (
	"strings"

	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
)

type nodeView struct {
	state   string
	authURL string
	certsOn bool
	dnsName string
	ipv4    string
}

func viewFromStatus(st *ipnstate.Status, browseURL string) nodeView {
	v := nodeView{state: st.BackendState, authURL: st.AuthURL}
	if v.authURL == "" {
		v.authURL = browseURL
	}
	v.certsOn = len(st.CertDomains) > 0 && st.CurrentTailnet != nil && st.CurrentTailnet.MagicDNSEnabled
	if st.Self != nil {
		v.dnsName = strings.TrimSuffix(st.Self.DNSName, ".")
	}
	for _, ip := range st.TailscaleIPs {
		if ip.Is4() {
			v.ipv4 = ip.String()
			break
		}
	}
	return v
}

func (v nodeView) ready() bool {
	return v.state == ipn.Running.String() && v.certsOn && v.dnsName != "" && v.ipv4 != ""
}

type loginStarter struct {
	hasAuthKey bool
	started    bool
}

func newLoginStarter(hasAuthKey bool) loginStarter {
	return loginStarter{hasAuthKey: hasAuthKey, started: true}
}

func (l *loginStarter) shouldStart(v nodeView) bool {
	if v.state != ipn.NeedsLogin.String() {
		l.started = false
		return false
	}
	if l.hasAuthKey || l.started || v.authURL != "" {
		return false
	}
	l.started = true
	return true
}

func (l *loginStarter) failed() {
	l.started = false
}

// StatusLine is the stdout line (without its newline) reporting the node's
// state: `needs-login <url>` while it waits for a login at url, `certs-off`
// when it runs but the tailnet has HTTPS certificates (or MagicDNS, which
// they need) off, `ready <dns-name> <ip>` once it serves, with the node's DNS
// name (no trailing dot) and tailnet IPv4, and `connecting` otherwise.
func StatusLine(v nodeView) string {
	switch {
	case v.state == ipn.NeedsLogin.String() && v.authURL != "":
		return "needs-login " + v.authURL
	case v.state != ipn.Running.String():
		return "connecting"
	case !v.certsOn:
		return "certs-off"
	case v.ready():
		return "ready " + v.dnsName + " " + v.ipv4
	default:
		return "connecting"
	}
}
