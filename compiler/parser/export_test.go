package parser

// NewBundle returns a Bundle of the modules linked into a.
func NewBundle(a *AST) *Bundle {
	b := &Bundle{Packages: make(map[string]*Package), Paths: make(map[int]*Package)}
	for pos, m := range a.imports {
		b.Packages[m.Package.Name] = m.Package
		b.Paths[pos] = m.Package
	}
	return b
}
