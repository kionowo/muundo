struct Coordinator {
    tenant_id: String,
}

impl Coordinator {
    fn build_key(&self, methods_key: &str) -> String {
        let parts_hash = digest(methods_key);
        let cache_key = format!("{}:{}:{}", self.tenant_id, methods_key, parts_hash);
        cache_key
    }
}
