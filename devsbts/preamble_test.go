package main

import (
	"fmt"
	"net/url"
	"strings"
	"testing"
	"unicode/utf8"
)

func parsePreamble(t *testing.T, line string) (ip, node, login string) {
	t.Helper()
	if len(line) > PreambleMax {
		t.Fatalf("preamble is %d bytes, over %d", len(line), PreambleMax)
	}
	body, ok := strings.CutSuffix(line, "\n")
	if !ok || strings.Contains(body, "\n") {
		t.Fatalf("preamble %q is not one line", line)
	}
	fields := strings.Split(body, " ")
	if len(fields) != 4 || fields[0] != "devsbts1" {
		t.Fatalf("preamble %q: want 4 fields after devsbts1", line)
	}
	dec := func(f string) string {
		if f == "-" {
			return ""
		}
		for i := 0; i < len(f); i++ {
			if c := f[i]; c != '%' && !isFieldByte(c) {
				t.Fatalf("field %q holds byte %q", f, c)
			}
		}
		s, err := url.PathUnescape(f)
		if err != nil {
			t.Fatalf("field %q: %v", f, err)
		}
		return s
	}
	return dec(fields[1]), dec(fields[2]), dec(fields[3])
}

func TestEscapeField(t *testing.T) {
	for in, want := range map[string]string{
		"":                  "-",
		"-":                 "%2D",
		"--":                "--",
		"sam-phone":         "sam-phone",
		"alice@github":      "alice@github",
		"fd7a:115c::1":      "fd7a:115c::1",
		"a b":               "a%20b",
		"100%":              "100%25",
		"tab\there\n":       "tab%09here%0A",
		"café":              "caf%C3%A9",
		"x+y/z?":            "x%2By%2Fz%3F",
		"\x7f":              "%7F",
		"devsandbox.ts.net": "devsandbox.ts.net",
	} {
		if got := EscapeField(in); got != want {
			t.Errorf("EscapeField(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestPreambleRoundTrips(t *testing.T) {
	cases := [][3]string{
		{"100.101.0.7", "sam-phone", "sam@example.com"},
		{"fd7a:115c:a1e0::1", "my laptop", "élodie@github"},
		{"", "", ""},
		{"100.64.0.1", "-", "100% sure\r\n"},
	}
	for _, c := range cases {
		line := Preamble(c[0], c[1], c[2])
		ip, node, login := parsePreamble(t, line)
		if ip != c[0] || node != c[1] || login != c[2] {
			t.Errorf("Preamble%q = %q, decodes to %q %q %q", c, line, ip, node, login)
		}
	}
	if got := Preamble("100.64.0.1", "", ""); got != "devsbts1 100.64.0.1 - -\n" {
		t.Errorf("empty identity: %q", got)
	}
}

func TestPreambleTruncatesToFit(t *testing.T) {
	ip := "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240"
	long := strings.Repeat("é", 400)
	cases := []struct{ node, login string }{
		{long, long},
		{"phone", long},
		{long, "sam@example.com"},
		{strings.Repeat("a", 600), strings.Repeat("\x01", 300)},
		{strings.Repeat("ab ", 200), "x"},
	}
	for i, c := range cases {
		line := Preamble(ip, c.node, c.login)
		if len(line) > PreambleMax {
			t.Fatalf("case %d: %d bytes", i, len(line))
		}
		_, node, login := parsePreamble(t, line)
		for name, pair := range map[string][2]string{"node": {node, c.node}, "login": {login, c.login}} {
			got, full := pair[0], pair[1]
			if !strings.HasPrefix(full, got) || !utf8.ValidString(got) || got == "" {
				t.Errorf("case %d: %s %q is not a non-empty rune-aligned prefix", i, name, got)
			}
		}
		if len(c.node) < 50 && node != c.node || len(c.login) < 50 && login != c.login {
			t.Errorf("case %d: short field was cut: %q %q", i, node, login)
		}
		if len(line) < PreambleMax-12 {
			t.Errorf("case %d: cut more than needed, %d bytes", i, len(line))
		}
	}
}

func ExamplePreamble() {
	fmt.Print(Preamble("100.101.0.7", "sam phone", "sam@example.com"))
	// Output: devsbts1 100.101.0.7 sam%20phone sam@example.com
}
