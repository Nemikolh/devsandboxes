package main

import (
	"strings"
	"unicode/utf8"
)

// PreambleMax is the longest preamble line, newline included, that
// serve-web accepts.
const PreambleMax = 512

const preamblePrefix = "devsbts1 "

// Preamble is the line written to serve-web before each connection's
// stream: `devsbts1 <peer-ip> <node> <login>\n`. Each field is EscapeField's
// encoding of the value. node and login are cut, at a rune boundary before
// escaping, so that the whole line fits in PreambleMax bytes.
func Preamble(peerIP, node, login string) string {
	ip := EscapeField(peerIP)
	budget := PreambleMax - len(preamblePrefix) - len(ip) - len("  \n")
	n, l := EscapeField(node), EscapeField(login)
	if len(n)+len(l) > budget {
		half := budget / 2
		switch {
		case len(n) <= half:
			l = escapeWithin(login, budget-len(n))
		case len(l) <= half:
			n = escapeWithin(node, budget-len(l))
		default:
			n = escapeWithin(node, half)
			l = escapeWithin(login, budget-half)
		}
	}
	return preamblePrefix + ip + " " + n + " " + l + "\n"
}

// EscapeField encodes one preamble field: `-` for an empty value, else the
// value's bytes with every byte outside `A-Z a-z 0-9 . _ ~ @ :` and `-`
// written as `%XX` (uppercase hex), except a value of exactly `-`, written
// `%2D`. The result never holds a space, a control byte or non-ASCII.
func EscapeField(s string) string {
	switch s {
	case "":
		return "-"
	case "-":
		return "%2D"
	}
	const hex = "0123456789ABCDEF"
	var b strings.Builder
	for i := 0; i < len(s); i++ {
		c := s[i]
		if isFieldByte(c) {
			b.WriteByte(c)
		} else {
			b.WriteByte('%')
			b.WriteByte(hex[c>>4])
			b.WriteByte(hex[c&15])
		}
	}
	return b.String()
}

func isFieldByte(c byte) bool {
	return 'A' <= c && c <= 'Z' || 'a' <= c && c <= 'z' || '0' <= c && c <= '9' ||
		strings.IndexByte("-._~@:", c) >= 0
}

func escapeWithin(s string, max int) string {
	for {
		e := EscapeField(s)
		if len(e) <= max || s == "" {
			return e
		}
		_, size := utf8.DecodeLastRuneInString(s)
		s = s[:len(s)-size]
	}
}
