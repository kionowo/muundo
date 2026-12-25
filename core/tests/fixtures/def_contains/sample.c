struct coordinator {
    const char *tenant_id;
};

const char *build_key(struct coordinator *cfg, const char *methods_key) {
    const char *parts_hash = digest(methods_key);
    const char *cache_key = join(cfg->tenant_id, methods_key, parts_hash);
    return cache_key;
}
