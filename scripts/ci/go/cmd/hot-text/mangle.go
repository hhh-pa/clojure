package main

import (
	"regexp"
	"strings"
)

const base62 = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
const basicTypes = "abcdefhijklmnopstuvxyz"

var (
	llvmSuffixRE = regexp.MustCompile(`\.llvm\.\d+$`)
	legacyV0RE   = regexp.MustCompile(`17h[0-9a-f]{16}E$`)
)

type span struct{ start, end int }

// v0Parser reads the subset of Rust's v0 symbol grammar needed to find
// disambiguators, crate hashes and backreference offsets to wildcard.
type v0Parser struct {
	s    string
	i    int
	wild []span
}

func (p *v0Parser) peek() byte {
	if p.i >= len(p.s) {
		return 0
	}
	return p.s[p.i]
}

func (p *v0Parser) eat(c byte) bool {
	if p.peek() == c {
		p.i++
		return true
	}
	return false
}

func (p *v0Parser) b62(wild bool) bool {
	start := p.i
	for p.peek() != 0 && p.peek() != '_' {
		if !strings.ContainsRune(base62, rune(p.peek())) {
			return false
		}
		p.i++
	}
	if !p.eat('_') {
		return false
	}
	if wild {
		// Keep the separator underscore after the wildcard, matching the
		// original linker-glob generator.
		p.wild = append(p.wild, span{start: start, end: p.i - 1})
	}
	return true
}

func (p *v0Parser) disambiguator() bool {
	if p.eat('s') {
		return p.b62(true)
	}
	return true
}

func (p *v0Parser) ident() bool {
	if !p.disambiguator() {
		return false
	}
	p.eat('u')
	n, end, ok := decimalIdent(p.s, p.i)
	if !ok {
		return false
	}
	p.i = end
	p.eat('_')
	if n > len(p.s)-p.i {
		return false
	}
	p.i += n
	return true
}

func decimalIdent(s string, at int) (int, int, bool) {
	if at >= len(s) || s[at] < '0' || s[at] > '9' {
		return 0, at, false
	}
	start := at
	for at < len(s) && s[at] >= '0' && s[at] <= '9' {
		at++
	}
	digits := s[start:at]
	if len(digits) > 1 && digits[0] == '0' {
		return 0, at, false
	}
	n := 0
	for i := 0; i < len(digits); i++ {
		d := int(digits[i] - '0')
		if n > (int(^uint(0)>>1)-d)/10 {
			return 0, at, false
		}
		n = n*10 + d
	}
	return n, at, true
}

func (p *v0Parser) path() bool {
	c := p.peek()
	if c == 0 {
		return false
	}
	p.i++
	switch c {
	case 'C':
		return p.ident()
	case 'M':
		return p.disambiguator() && p.path() && p.parseType()
	case 'X':
		return p.disambiguator() && p.path() && p.parseType() && p.path()
	case 'Y':
		return p.parseType() && p.path()
	case 'N':
		if !asciiLetter(p.peek()) {
			return false
		}
		p.i++
		if !p.path() {
			return false
		}
		return p.ident()
	case 'I':
		if !p.path() {
			return false
		}
		for !p.eat('E') {
			if p.peek() == 0 || !p.genericArg() {
				return false
			}
		}
		return true
	case 'B':
		return p.b62(true)
	default:
		return false
	}
}

func (p *v0Parser) genericArg() bool {
	if p.eat('L') {
		return p.b62(false)
	}
	if p.eat('K') {
		return p.constant()
	}
	return p.parseType()
}

func (p *v0Parser) constant() bool {
	if p.eat('p') {
		return true
	}
	if p.eat('B') {
		return p.b62(true)
	}
	if !p.parseType() {
		return false
	}
	p.eat('n')
	for p.peek() != 0 && strings.ContainsRune("0123456789abcdef", rune(p.peek())) {
		p.i++
	}
	return p.eat('_')
}

func (p *v0Parser) fnSig() bool {
	if p.eat('G') && !p.b62(false) {
		return false
	}
	p.eat('U')
	if p.eat('K') {
		if p.peek() == 'C' {
			p.i++
		} else if !p.ident() {
			return false
		}
	}
	for !p.eat('E') {
		if p.peek() == 0 || !p.parseType() {
			return false
		}
	}
	return p.parseType()
}

func (p *v0Parser) parseType() bool {
	c := p.peek()
	switch {
	case c == 0:
		return false
	case strings.ContainsRune(basicTypes, rune(c)):
		p.i++
		return true
	case strings.ContainsRune("CMXYNI", rune(c)):
		return p.path()
	case c == 'B':
		p.i++
		return p.b62(true)
	case c == 'A':
		p.i++
		return p.parseType() && p.constant()
	case c == 'S':
		p.i++
		return p.parseType()
	case c == 'R' || c == 'Q':
		p.i++
		if p.eat('L') && !p.b62(false) {
			return false
		}
		return p.parseType()
	case c == 'P' || c == 'O':
		p.i++
		return p.parseType()
	case c == 'F':
		p.i++
		return p.fnSig()
	case c == 'D':
		p.i++
		if p.eat('G') && !p.b62(false) {
			return false
		}
		for !p.eat('E') {
			if p.peek() == 0 || !p.path() {
				return false
			}
			for p.eat('p') {
				if !p.ident() || !p.parseType() {
					return false
				}
			}
		}
		return p.eat('L') && p.b62(false)
	case c == 'T':
		p.i++
		for !p.eat('E') {
			if p.peek() == 0 || !p.parseType() {
				return false
			}
		}
		return true
	default:
		return false
	}
}

func asciiLetter(c byte) bool {
	return c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z'
}

// globSymbol returns a toolchain-stable glob for a Rust symbol. It
// wildcarded v0 disambiguators, crate hashes and backreference offsets;
// legacy hashes and LLVM promotion suffixes are handled as well.
func globSymbol(sym string) string {
	base := llvmSuffixRE.ReplaceAllString(sym, "")
	if strings.HasPrefix(base, "_R") {
		p := &v0Parser{s: base[2:]}
		for p.i < len(p.s) && p.s[p.i] >= '0' && p.s[p.i] <= '9' {
			p.i++
		}
		if !p.path() {
			return sym
		}
		if p.i < len(p.s) && strings.ContainsRune("CMXYNIB", rune(p.peek())) {
			if !p.path() {
				return sym
			}
		}
		var out strings.Builder
		out.WriteString("_R")
		at := 0
		for _, s := range p.wild {
			if s.start < at || s.end > len(p.s) {
				return sym
			}
			out.WriteString(p.s[at:s.start])
			out.WriteByte('*')
			at = s.end
		}
		out.WriteString(p.s[at:])
		out.WriteByte('*')
		return out.String()
	}
	if strings.HasPrefix(base, "_ZN") && legacyV0RE.MatchString(base) {
		return base[:len(base)-17] + "*"
	}
	return sym
}
