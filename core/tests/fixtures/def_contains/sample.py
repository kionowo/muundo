class Coordinator:
    def build_key(self, methods_key):
        parts_hash = digest(methods_key)
        cache_key = f"{self.tenant_id}:{methods_key}:{parts_hash}"
        return cache_key
