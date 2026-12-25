struct Coordinator {
    const char *tenant_id;

    const char *build_key(const char *methods_key) {
        const char *parts_hash = digest(methods_key);
        const char *cache_key = join(this->tenant_id, methods_key, parts_hash);
        return cache_key;
    }
};
