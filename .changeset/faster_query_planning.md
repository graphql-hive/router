---
hive-router: patch
node-addon: patch
---

# Faster query planning

Planning large queries is up to three times faster. Fields that several types of an interface or union share are planned once for all of them, an entity call for every type at the same spot is made once, and a search for how to reach a field is reused when it starts from the same place.

Some plans list the same fetches in a different order.
