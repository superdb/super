# Prints each query in queries.spq and its optimized plan, or its error, then
# the plan that runs on two paths if it's different.
grep -v '^#' queries.spq | while IFS= read -r q; do
  super compile -dynamic -C -O "$q" > plan 2>&1 || true
  super compile -dynamic -C -P 2 "$q" > parallel 2>&1 || true
  printf '## %s\n' "$q"
  cat plan
  cmp -s plan parallel || { echo "-- parallelized"; cat parallel; }
done | tr '\0' '?'  # YAML can't have a NUL.
