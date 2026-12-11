//go:build !(darwin || dragonfly || freebsd || illumos || linux || netbsd || openbsd || windows)

package packages

import "os"

// lockFile does nothing on systems without file locking.
func lockFile(*os.File) error {
	return nil
}
