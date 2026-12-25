package web

import st "example.com/depot/service/store"

// Hits counts through an aliased import.
func Hits() int {
	return st.Count()
}
