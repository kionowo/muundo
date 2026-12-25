workspace "Shop" "The reference shop of muundo's architecture check." {

    model {
        shop = softwareSystem "Shop" {
            web = container "Web" "The web application" "Python" {
                properties {
                    "muundo.paths" "shop/web/**"
                }
            }
            api = container "API" "Orders and payments" "FastAPI" {
                properties {
                    "muundo.paths" "shop/api/**"
                    "muundo.serves" "/api/**"
                }
                store = component "Store" "Orders in the database" "Python" {
                    properties {
                        "muundo.paths" "shop/api/store/**"
                    }
                }
                billing = component "Billing" "Charges through Stripe" "Python" {
                    properties {
                        "muundo.paths" "shop/api/billing/**"
                    }
                }
            }
            worker = container "Worker" "Background jobs" "Python" {
                properties {
                    "muundo.paths" "shop/worker/**"
                }
            }
            shared = container "Shared" "Formatting" "Python" {
                properties {
                    "muundo.paths" "shop/shared/**"
                }
            }
            db = container "Database" "Orders and users" "PostgreSQL" "Database" {
                properties {
                    "muundo.tables" "*"
                }
            }
        }
        stripe = softwareSystem "Stripe" "Payments" "External" {
            properties {
                "muundo.modules" "stripe"
            }
        }

        web -> api "Calls" "HTTPS"
        web -> store "Reads orders directly" "" "forbidden"
        web -> db "Queries" "" "forbidden"
        worker -> db "Queries" "" "forbidden"
        api -> db "Queries" "" "forbidden"
        store -> db "Reads and writes" "SQL"
        web -> stripe "Pays" "" "forbidden"
        worker -> stripe "Pays" "" "forbidden"
        shared -> stripe "Pays" "" "forbidden"
        api -> stripe "Pays" "" "forbidden"
        billing -> stripe "Charges" "HTTPS"
        worker -> web "Renders" "" "forbidden"
    }

    views {
        container shop {
            include *
            autolayout lr
        }
    }
}
