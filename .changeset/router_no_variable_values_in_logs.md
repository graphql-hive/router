---
hive-router: patch
---

# Variable values stay out of the variable coercion logs

At debug level the router logged every coerced variable with its value, and the warning for a variable that can't be coerced quoted the value. Both now log only names: which variables have a value, and which variable (with the path inside it) was rejected. The error the client gets hasn't changed.
