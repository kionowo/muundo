// Package batch runs background jobs.
package batch

import (
	"database/sql"

	"example.com/depot/web"
)

// Conn is a connection the batch should not hold.
var Conn *sql.DB

// Heading renders a page title in a job.
func Heading() string {
	return web.Title()
}

// Run calls what it is handed.
func Run(done func()) {
	done()
}
