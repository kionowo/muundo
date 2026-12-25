// Package service is what the web layer is meant to use.
package service

import "example.com/depot/service/store"

// List lists the orders through the store.
func List() string {
	return store.OrderStore{}.All()
}
