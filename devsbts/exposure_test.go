package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

var forbiddenNames = []string{
	"ListenFunnel", "ListenService", "ListenPacket", "ListenSSH",
	"SetServeConfig", "ServeConfig", "Funnel",
	"RunWebClient", "Ephemeral",
	"AdvertiseRoutes", "AdvertiseServices", "ExitNode", "AdvertiseExitNode",
	"Taildrop", "FileTargets", "PushFile", "SSH", "RunSSH",
	"EditPrefs", "SetPrefs", "RegisterFallbackTCPHandler", "Loopback",
}

func sourceFiles(t *testing.T) (*token.FileSet, []*ast.File) {
	t.Helper()
	paths, err := filepath.Glob("*.go")
	if err != nil {
		t.Fatal(err)
	}
	fset := token.NewFileSet()
	var files []*ast.File
	for _, p := range paths {
		if strings.HasSuffix(p, "_test.go") {
			continue
		}
		src, err := os.ReadFile(p)
		if err != nil {
			t.Fatal(err)
		}
		f, err := parser.ParseFile(fset, p, src, 0)
		if err != nil {
			t.Fatal(err)
		}
		files = append(files, f)
	}
	if len(files) == 0 {
		t.Fatal("no sources found")
	}
	return fset, files
}

func isForbidden(name string) bool {
	if strings.HasPrefix(name, "Listen") && name != "ListenTLS" {
		return true
	}
	for _, f := range forbiddenNames {
		if strings.Contains(name, f) {
			return true
		}
	}
	return false
}

func TestNodeEnablesOnlyTheTLSListener(t *testing.T) {
	fset, files := sourceFiles(t)
	listenTLS := 0
	for _, f := range files {
		ast.Inspect(f, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.SelectorExpr:
				if isForbidden(n.Sel.Name) {
					t.Errorf("%s: uses %s", fset.Position(n.Pos()), n.Sel.Name)
				}
			case *ast.KeyValueExpr:
				if k, ok := n.Key.(*ast.Ident); ok && isForbidden(k.Name) {
					t.Errorf("%s: sets %s", fset.Position(n.Pos()), k.Name)
				}
			case *ast.CallExpr:
				sel, ok := n.Fun.(*ast.SelectorExpr)
				if !ok || sel.Sel.Name != "ListenTLS" {
					return true
				}
				listenTLS++
				if len(n.Args) != 2 || lit(n.Args[0]) != `"tcp"` || lit(n.Args[1]) != `":443"` {
					t.Errorf("%s: ListenTLS must be called with \"tcp\", \":443\"", fset.Position(n.Pos()))
				}
			}
			return true
		})
	}
	if listenTLS != 1 {
		t.Errorf("ListenTLS called %d times, want 1", listenTLS)
	}
}

func lit(e ast.Expr) string {
	if b, ok := e.(*ast.BasicLit); ok {
		return b.Value
	}
	return ""
}

func TestExposureCheckCatchesForbiddenNames(t *testing.T) {
	for _, name := range []string{"ListenFunnel", "ListenService", "ListenPacket", "Listen", "SetServeConfig", "RunWebClient", "AdvertiseRoutes", "ExitNodeID", "FileTargets", "RunSSH", "Loopback"} {
		if !isForbidden(name) {
			t.Errorf("%s passes the exposure check", name)
		}
	}
	for _, name := range []string{"ListenTLS", "WhoIs", "Status", "WatchIPNBus", "LocalClient"} {
		if isForbidden(name) {
			t.Errorf("%s fails the exposure check", name)
		}
	}
}

func TestLogUploadOffBeforeStart(t *testing.T) {
	fset, files := sourceFiles(t)
	var knob, start token.Pos
	for _, f := range files {
		for _, d := range f.Decls {
			fn, ok := d.(*ast.FuncDecl)
			if !ok || fn.Name.Name != "run" {
				continue
			}
			ast.Inspect(fn.Body, func(n ast.Node) bool {
				call, ok := n.(*ast.CallExpr)
				if !ok {
					return true
				}
				sel, ok := call.Fun.(*ast.SelectorExpr)
				if !ok {
					return true
				}
				pkg, _ := sel.X.(*ast.Ident)
				switch {
				case pkg != nil && pkg.Name == "envknob" && sel.Sel.Name == "SetNoLogsNoSupport" && knob == token.NoPos:
					knob = call.Pos()
				case pkg != nil && pkg.Name == "srv" && sel.Sel.Name == "Start" && start == token.NoPos:
					start = call.Pos()
				}
				return true
			})
		}
	}
	if knob == token.NoPos || start == token.NoPos {
		t.Fatalf("run: envknob.SetNoLogsNoSupport at %v, srv.Start at %v", fset.Position(knob), fset.Position(start))
	}
	if knob > start {
		t.Errorf("envknob.SetNoLogsNoSupport (%s) comes after srv.Start (%s)", fset.Position(knob), fset.Position(start))
	}
}
