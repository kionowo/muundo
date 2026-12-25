using Shop.Service.Store;

namespace Shop.Service
{
    /// The service the web layer is meant to use.
    public class Catalog
    {
        private readonly OrderStore store = new OrderStore();

        public string List() => store.All();
    }
}
