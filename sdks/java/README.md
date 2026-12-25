# muundo-client (Java)

A thin HTTP client for the muundo analysis server (`muundo-server`). It uses
the JDK's `java.net.http` and Jackson for JSON. Java 11 or later.

```xml
<dependency>
  <groupId>dev.muundo</groupId>
  <artifactId>muundo-client</artifactId>
  <version>0.1.0</version>
</dependency>
```

Gradle: `implementation("dev.muundo:muundo-client:0.1.0")`.

```java
import com.fasterxml.jackson.databind.JsonNode;
import dev.muundo.MuundoClient;
import dev.muundo.MuundoException;
import java.util.List;

MuundoClient client = new MuundoClient("http://localhost:8080", "secret");
JsonNode report = client.analyze("/path/to/repo", List.of(), true, true);
System.out.println(report.get("repository_name").asText() + " " + report.get("entities").size());

try {
    client.architecture("version = 2", "toml", null);
} catch (MuundoException e) {
    System.out.println(e.status() + " " + e.reason()); // 400 invalid_declaration
}
```

Kotlin on the JVM uses this package directly.

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
