package lib

// Base runs.
type Base struct{}

// Run answers one.
func (b Base) Run() int { return 1 }

// Helper answers one when asked.
func Helper(x bool) int {
	if x {
		return 1
	}
	return 0
}
