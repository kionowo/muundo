package web

// Peek calls All on anything that has one.
func Peek(s interface{ All() string }) string {
	return s.All()
}
