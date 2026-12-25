package web

import . "example.com/depot/service/store"

// Seen counts through a dot import.
func Seen() int {
	return Count()
}
