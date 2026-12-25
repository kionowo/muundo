// Package store is the one place allowed to write SQL and hold a database.
package store

import "database/sql"

// OrderStore reads and writes orders.
type OrderStore struct {
	db *sql.DB
}

// All lists every order.
func (s OrderStore) All() string {
	return "SELECT id, total FROM orders"
}

// Count counts the orders.
func Count() int {
	return 0
}
