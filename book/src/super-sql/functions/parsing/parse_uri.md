# parse_uri

parse a string URI into a structured record

## Synopsis

```
parse_uri(uri: string) -> record
```

## Description

The `parse_uri` function parses the `uri` argument that must have the form of a
[Uniform Resource Identifier](https://en.wikipedia.org/wiki/Uniform_Resource_Identifier)
into a structured URI comprising the parsed components as a record
whose type, when every component is present, is:
```
{
  scheme: string,
  opaque: string,
  user: string,
  password: string,
  host: string,
  port: uint16,
  path: string,
  query: map{string:[string]},
  fragment: string
}
```
Components that are absent from `uri` or empty are `null` (of type `null`),
so the type of the result depends on which components are present.
If `uri` can't be parsed, for example because its port is out of range, the
result is an error.

## Examples

---

_All components present_

```mdtest-spq {data-layout="stacked"}
# spq
values parse_uri(this)
# input
"scheme://user:password@host:12345/path?a=1&a=2&b=3&c=#fragment"
# expected output
{scheme:"scheme",opaque:null,user:"user",password:"password",host:"host",port:12345::uint16,path:"/path",query:map{"a":["1","2"],"b":["3"],"c":[""]},fragment:"fragment"}
```

---

_Absent components are null_

```mdtest-spq {data-layout="stacked"}
# spq
values parse_uri(this)
# input
"https://example.com/index.html"
# expected output
{scheme:"https",opaque:null,user:null,password:null,host:"example.com",port:null,path:"/index.html",query:null,fragment:null}
```
