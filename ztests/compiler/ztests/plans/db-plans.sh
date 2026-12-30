# Prints each query in queries.spq, its optimized plan, or its error, the plan
# that runs on two paths if it's different, and what -describe reports.  In
# the queries, $ASC is the ID of the table asc and $MAIN is the commit at the
# tip of its branch main.  The plans have names in place of IDs.
super db init -q db
super db attach -q db
super db create -q -orderby id logs2
super db create -q -orderby id logs1
super db create -q -orderby ts asc
super db create -q -orderby ts:desc desc
super db create -q -orderby host,ts multi
super db create -q empty
load() { super db load -q -use "$1" -; }
echo '{ts:1,x:1} {ts:2,x:"two"}' | load asc
super db branch -q -use asc dev
echo '{ts:3,y:4.5}' | load asc@dev
echo '{ts:1,s:"a"}' | load desc
echo '{host:"a",ts:1}' | load multi
echo '{id:1,msg:"hi"}' | load logs1
echo '{id:2,msg:"there",n:1}' | load logs2

super db -f line -c 'from :tables | values f"s/{id}/<{name}>/g"' > names.sed
for t in logs1 logs2 desc multi empty asc; do
  super db -f line -c "from $t:branches | values f\"s/{branch.commit}/<{branch.name}>/g\"" >> names.sed
done
ASC=$(sed -n 's,^s/\(.*\)/<asc>/g$,\1,p' names.sed)
MAIN=$(sed -n 's,^s/\(.*\)/<main>/g$,\1,p' names.sed | tail -1)

grep -v '^#' queries.spq | while IFS= read -r line; do
  q=${line//'$ASC'/$ASC}
  q=${q//'$MAIN'/$MAIN}
  super db compile -C -O "$q" > plan 2>&1 || true
  super db compile -C -P 2 "$q" > parallel 2>&1 || true
  super db compile -describe -s "$q" > describe 2>&1 || true
  printf '## %s\n' "$line"
  cat plan
  cmp -s plan parallel || { echo "-- parallelized"; cat parallel; }
  cmp -s plan describe || { echo "-- describe"; cat describe; }
done | sed -f names.sed
