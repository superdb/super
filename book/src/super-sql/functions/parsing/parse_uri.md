# parse_uri

parse a string URI into a structured record

## Synopsis

```
parse_uri(uri: string) -> record
```

## Description

The `parse_uri` function parses the `uri` argument that must have the form of a
[Uniform Resource Identifier](https://en.wikipedia.org/wiki/Uniform_Resource_Identifier)
into a structured URI comprising the parsed components as a record of type:
```
{
  scheme: string,
  opaque?: string,
  user?: string,
  password?: string,
  host?: string,
  port?: uint16,
  path: string,
  query?: map{string:[string]},
  fragment?: string
}
```
The `scheme` and `path` fields are always present, since every URI has them,
and are `""` when empty, e.g., the path of `https://example.com` or the
scheme of a relative reference like `/search?q=superdb`.  The other fields
are [optional](../../../formats/model.md#21-record) and are absent when the
component is absent from `uri` or empty.  Use
[is_ok](../generics/is_ok.md) to test whether a component is present, or the
`??` operator (see [None and Missing](../../types/none.md#none)) to supply a
default.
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
{scheme:"scheme",opaque?:none::string,user?:"user",password?:"password",host?:"host",port?:12345::uint16,path:"/path",query?:map{"a":["1","2"],"b":["3"],"c":[""]},fragment?:"fragment"}
```

---

_Absent components are none_

```mdtest-spq {data-layout="stacked"}
# spq
values parse_uri(this)
# input
"https://example.com/index.html"
# expected output
{scheme:"https",opaque?:none::string,user?:none::string,password?:none::string,host?:"example.com",port?:none::uint16,path:"/index.html",query?:none::map{string:[string]},fragment?:none::string}
```

---

_The scheme and path are empty strings when absent_

```mdtest-spq {data-layout="stacked"}
# spq
values parse_uri(this)
# input
"https://example.com"
"/search?q=superdb"
# expected output
{scheme:"https",opaque?:none::string,user?:none::string,password?:none::string,host?:"example.com",port?:none::uint16,path:"",query?:none::map{string:[string]},fragment?:none::string}
{scheme:"",opaque?:none::string,user?:none::string,password?:none::string,host?:none::string,port?:none::uint16,path:"/search",query?:map{"q":["superdb"]},fragment?:none::string}
```

---

_Supply a default port and test for a query_

```mdtest-spq
# spq
values {input:this, uri:parse_uri(this)}
| values {input, port:uri.port ?? 443::uint16, has_query:is_ok(uri.query)}
# input
"https://example.com:8443/search?q=superdb"
"https://example.com/index.html"
# expected output
{input:"https://example.com:8443/search?q=superdb",port:8443::uint16,has_query:true}
{input:"https://example.com/index.html",port:443::uint16,has_query:false}
```
