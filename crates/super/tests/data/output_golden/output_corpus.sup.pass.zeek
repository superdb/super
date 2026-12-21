#separator \x09
#set_separator	,
#empty_field	(empty)
#unset_field	-
#fields	a	s	f	b
#types	int	string	double	bool
1	x	1.5	T
2	y	-0	F

--- stderr (exit status: 1)
type null: type cannot be represented in zeek format
