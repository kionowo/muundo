package web

// CountUsers writes SQL in the web layer.
func CountUsers() string {
	return "SELECT COUNT(*) FROM users"
}
