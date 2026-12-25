# The library — architecture

The web layer reads books through the catalog service; only the store
touches the database and JDBC; the batch never renders a page.

```mermaid
C4Container
title The library
System_Boundary(lib, "Library") {
    Container(web, "Web", "Java")
    Container_Boundary(service, "Service") {
        Component(store, "Book store", "Java")
    }
    Container(batch, "Batch", "Java")
    Container(common, "Common", "Java")
    ContainerDb(db, "Database", "PostgreSQL")
}
System_Ext(jdbc, "JDBC")

Rel(web, service, "Reads books")
Rel(web, store, "Reads directly", "", "", "", "forbidden")
Rel(web, db, "Queries", "", "", "", "forbidden")
Rel(batch, db, "Queries", "", "", "", "forbidden")
Rel(service, db, "Queries", "", "", "", "forbidden")
Rel(store, db, "Reads and writes", "SQL")
Rel(web, jdbc, "Connects", "", "", "", "forbidden")
Rel(batch, jdbc, "Connects", "", "", "", "forbidden")
Rel(service, jdbc, "Connects", "", "", "", "forbidden")
Rel(common, jdbc, "Connects", "", "", "", "forbidden")
Rel(store, jdbc, "Connects")
Rel(batch, web, "Renders", "", "", "", "forbidden")
```

Where each element lives in the code:

<!-- muundo web paths src/main/java/com/lib/web/** -->
<!-- muundo service paths src/main/java/com/lib/service/** -->
<!-- muundo store paths src/main/java/com/lib/service/store/** -->
<!-- muundo batch paths src/main/java/com/lib/batch/** -->
<!-- muundo common paths src/main/java/com/lib/common/** -->
<!-- muundo db tables * -->
<!-- muundo jdbc modules java.sql -->
