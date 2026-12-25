package web

import "example.com/depot/service/store"

// Everything reached past the service.
func Everything() string {
	return store.OrderStore{}.All()
}

// Total counts through the store.
func Total() int {
	return store.Count()
}
