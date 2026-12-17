// Command devsbts is devsandbox's Tailscale sidecar: a tsnet node that puts
// the web dashboard on the tailnet. `devsandbox serve-web` runs it as a child
// so Tailscale's code stays out of serve-web and the daemon.
//
// Beyond tsnet's built-in PeerAPI, the node enables nothing but one TLS
// listener on :443: no serve, funnel, SSH, routes, exit node, Taildrop, web
// client or local loopback proxy (exposure_test.go checks it). Each accepted
// connection is handed to serve-web over the unix socket --socket names,
// after one preamble line (see Preamble) naming the peer from WhoIs; the
// decrypted stream follows unchanged.
//
// Stdout carries one status line per state change (see StatusLine), which
// serve-web passes on to the daemon. tsnet's own logs are kept only in the
// state dir, never uploaded (TS_NO_LOGS_NO_SUPPORT). The auth key, if any,
// comes from TS_AUTHKEY; without one, a node needing login again after start
// (expired key) asks for a fresh login URL, tsnet asking for the first. The
// sidecar exits on stdin EOF (the parent holds stdin) and on SIGTERM; fatal
// errors go to stderr, exit 1.
package main

import (
	"bufio"
	"context"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"syscall"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/envknob"
	"tailscale.com/ipn"
	"tailscale.com/tsnet"
)

func main() {
	dir := flag.String("dir", "", "state directory, created 0700 if missing")
	hostname := flag.String("hostname", "", "the node's name in the tailnet")
	socket := flag.String("socket", "", "unix socket each connection is handed to")
	flag.Parse()
	if *dir == "" || *hostname == "" || *socket == "" || flag.NArg() != 0 {
		fmt.Fprintln(os.Stderr, "usage: devsbts --dir <state dir> --hostname <name> --socket <unix socket>")
		os.Exit(2)
	}
	if err := run(*dir, *hostname, *socket); err != nil {
		fmt.Fprintf(os.Stderr, "devsbts: %v\n", err)
		os.Exit(1)
	}
}

func run(dir, hostname, socket string) error {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("state dir: %w", err)
	}
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, os.Interrupt)
	defer stop()
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	go func() {
		io.Copy(io.Discard, os.Stdin)
		cancel()
	}()

	envknob.SetNoLogsNoSupport()
	discard := func(string, ...any) {}
	srv := &tsnet.Server{
		Dir:      dir,
		Hostname: hostname,
		Logf:     discard,
		UserLogf: discard,
	}
	defer srv.Close()
	if err := srv.Start(); err != nil {
		return fmt.Errorf("start: %w", err)
	}
	lc, err := srv.LocalClient()
	if err != nil {
		return fmt.Errorf("local client: %w", err)
	}

	listenErr := make(chan error, 1)
	err = watchStatus(ctx, lc, newStatusWriter(os.Stdout), func() {
		go func() { listenErr <- serve(ctx, srv, lc, socket) }()
	}, listenErr)
	if ctx.Err() != nil {
		return nil
	}
	return err
}

func watchStatus(ctx context.Context, lc *local.Client, out *statusWriter, onReady func(), listenErr <-chan error) error {
	watcher, err := lc.WatchIPNBus(ctx, ipn.NotifyInitialState)
	if err != nil {
		return fmt.Errorf("watch: %w", err)
	}
	defer watcher.Close()

	wake := make(chan struct{}, 1)
	busErr := make(chan error, 1)
	var browseURL string
	urls := make(chan string, 1)
	go func() {
		for {
			n, err := watcher.Next()
			if err != nil {
				busErr <- err
				return
			}
			if n.ErrMessage != nil {
				fmt.Fprintf(os.Stderr, "devsbts: backend: %s\n", *n.ErrMessage)
			}
			if n.BrowseToURL != nil {
				select {
				case <-urls:
				default:
				}
				urls <- *n.BrowseToURL
			}
			if n.State != nil || n.BrowseToURL != nil {
				select {
				case wake <- struct{}{}:
				default:
				}
			}
		}
	}()

	tick := time.NewTicker(5 * time.Second)
	defer tick.Stop()
	listening := false
	login := newLoginStarter(os.Getenv("TS_AUTHKEY") != "" || os.Getenv("TS_AUTH_KEY") != "")
	for {
		select {
		case <-ctx.Done():
			return nil
		case err := <-busErr:
			return fmt.Errorf("watch: %w", err)
		case err := <-listenErr:
			return err
		case u := <-urls:
			browseURL = u
		case <-wake:
		case <-tick.C:
		}
		sctx, scancel := context.WithTimeout(ctx, 5*time.Second)
		st, err := lc.Status(sctx)
		scancel()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return fmt.Errorf("status: %w", err)
		}
		if st.BackendState != ipn.NeedsLogin.String() {
			browseURL = ""
		}
		v := viewFromStatus(st, browseURL)
		if login.shouldStart(v) {
			lctx, lcancel := context.WithTimeout(ctx, 5*time.Second)
			if err := lc.StartLoginInteractive(lctx); err != nil && ctx.Err() == nil {
				fmt.Fprintf(os.Stderr, "devsbts: login: %v\n", err)
				login.failed()
			}
			lcancel()
		}
		if err := out.emit(StatusLine(v)); err != nil {
			return fmt.Errorf("stdout: %w", err)
		}
		if v.ready() && !listening {
			listening = true
			onReady()
		}
	}
}

func serve(ctx context.Context, srv *tsnet.Server, lc *local.Client, socket string) error {
	ln, err := srv.ListenTLS("tcp", ":443")
	if err != nil {
		return fmt.Errorf("listen: %w", err)
	}
	go func() {
		<-ctx.Done()
		ln.Close()
	}()
	ident := whoisIdentify(lc)
	for {
		c, err := ln.Accept()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return fmt.Errorf("accept: %w", err)
		}
		go handleConn(ctx, c, ident, socket)
	}
}

type statusWriter struct {
	w    *bufio.Writer
	last string
}

func newStatusWriter(w io.Writer) *statusWriter {
	return &statusWriter{w: bufio.NewWriter(w)}
}

func (s *statusWriter) emit(line string) error {
	if line == s.last {
		return nil
	}
	s.last = line
	if _, err := s.w.WriteString(line + "\n"); err != nil {
		return err
	}
	return s.w.Flush()
}
