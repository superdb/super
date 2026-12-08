package jsonvec

import "slices"

// Heuristic thresholds for treating the objects at a path as maps (see
// MapPaths.Detect).
const (
	// MinMapKeys is the minimum number of distinct keys.
	MinMapKeys = 64
	// MinMapObjects is the minimum number of objects, so a lone object with
	// many keys, which could as well be a wide record, isn't taken for a map.
	MinMapObjects = 2
	// MaxMapKeyFraction is the maximum fraction of the objects that a key
	// appears in on average (unless keys appear only once on average).
	MaxMapKeyFraction = 0.1
)

// MapPaths is a tree of the paths into JSON values (through object keys,
// array elements, and map values) whose objects are maps.  The zero value
// has no maps.
type MapPaths struct {
	root *pathNode
}

type pathNode struct {
	isMap  bool
	fields map[string]*pathNode
	// elem is the node for the elements of an array.
	elem *pathNode
	// val is the node for the values of a map.
	val *pathNode
}

func (n *pathNode) isMapNode() bool {
	return n != nil && n.isMap
}

func (n *pathNode) field(name string) *pathNode {
	if n == nil {
		return nil
	}
	if n.isMap {
		return n.val
	}
	return n.fields[name]
}

func (n *pathNode) elemNode() *pathNode {
	if n == nil {
		return nil
	}
	return n.elem
}

// Len returns the number of map paths.
func (p *MapPaths) Len() int {
	return countMaps(p.root)
}

func countMaps(n *pathNode) int {
	if n == nil {
		return 0
	}
	count := countMaps(n.elem) + countMaps(n.val)
	if n.isMap {
		count++
	}
	for _, child := range n.fields {
		count += countMaps(child)
	}
	return count
}

// Clone returns a copy of p.
func (p *MapPaths) Clone() *MapPaths {
	return &MapPaths{root: cloneNode(p.root)}
}

func cloneNode(n *pathNode) *pathNode {
	if n == nil {
		return nil
	}
	out := &pathNode{isMap: n.isMap, elem: cloneNode(n.elem), val: cloneNode(n.val)}
	if n.fields != nil {
		out.fields = make(map[string]*pathNode, len(n.fields))
		for name, child := range n.fields {
			out.fields[name] = cloneNode(child)
		}
	}
	return out
}

// pathElem is an element of a path: a key, an array's elements (elem), or a
// map's values (val).
type pathElem struct {
	key  string
	elem bool
	val  bool
}

func (p *MapPaths) add(path []pathElem) {
	if p.root == nil {
		p.root = &pathNode{}
	}
	n := p.root
	for _, e := range path {
		var child *pathNode
		switch {
		case e.elem:
			if n.elem == nil {
				n.elem = &pathNode{}
			}
			child = n.elem
		case e.val:
			if n.val == nil {
				n.val = &pathNode{}
			}
			child = n.val
		default:
			if n.fields == nil {
				n.fields = make(map[string]*pathNode)
			}
			if child = n.fields[e.key]; child == nil {
				child = &pathNode{}
				n.fields[e.key] = child
			}
		}
		n = child
	}
	n.isMap = true
}

// Detect adds to p the paths of the records in v that look like maps, i.e.,
// that are at least MinMapObjects objects with at least MinMapKeys distinct
// keys, each of which appears in at most MaxMapKeyFraction of the objects on
// average (or in only one object on average), and reports whether it added
// any.
func (p *MapPaths) Detect(v Value) bool {
	n := p.Len()
	p.detect(v, nil)
	return p.Len() > n
}

func (p *MapPaths) detect(v Value, path []pathElem) {
	switch v := v.(type) {
	case *Element:
		p.detect(v.Value, path)
	case *Union:
		for _, val := range v.Values() {
			p.detect(val, path)
		}
	case *Array:
		p.detect(v.Inner, append(slices.Clip(path), pathElem{elem: true}))
	case *Map:
		if inner := v.Inner(); inner != nil {
			p.detect(inner, append(slices.Clip(path), pathElem{val: true}))
		}
	case *Record:
		if looksLikeMap(v) {
			p.add(path)
			return
		}
		for name, idx := range v.LUT {
			p.detect(v.Fields[idx].Value, append(slices.Clip(path), pathElem{key: name}))
		}
	}
}

func looksLikeMap(r *Record) bool {
	keys := len(r.Fields)
	if keys < MinMapKeys || r.rows < MinMapObjects {
		return false
	}
	// avg is the average number of objects each key appears in.
	avg := float64(r.present) / float64(keys)
	return avg <= max(1, MaxMapKeyFraction*float64(r.rows))
}
