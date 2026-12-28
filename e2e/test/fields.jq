# What is wrong with one JSON result, by the declaration of its command in `mediactl schema`. Prints nothing when all is right.
# Input: the result. $command: the entry of the schema.
# Not named $type: an argument $x of a jq function also hides the filter x.
def fits($declared): . as $value | $declared | split("|")
  | any(.[]; if . == "integer" then ($value | type == "number" and floor == .) else . == ($value | type) end);

def faults($fields; $place): . as $object
  | if type != "object" then "\($place) is not an object" else
    ($fields[] | . as $field
      | if $object | has($field.name) | not then "\($place).\($field.name) is missing"
        elif $object[$field.name] | fits($field.type) | not then "\($place).\($field.name) is not \($field.type)"
        elif $field.enum and $object[$field.name] != null and ([$object[$field.name]] - $field.enum) != []
          then "\($place).\($field.name) is not one of its declared words"
        else empty end),
    ((keys - [$fields[].name])[] | "\($place).\(.) is not declared")
  end;

if $command.is_list then
  faults($command.envelope_fields + [{name: "items", type: "array"}, {name: "total", type: "integer"}, {name: "truncated", type: "boolean"}]; "result"),
  (.items? // [] | to_entries[] | .key as $index | .value | faults($command.output_fields; "items[\($index)]"))
elif $command.output_fields == [] then empty
else faults($command.output_fields + $command.envelope_fields; "result") end
