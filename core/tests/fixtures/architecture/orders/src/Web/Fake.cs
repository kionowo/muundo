using Shop.Service.Store;

namespace Shop.Web
{
    /// Implementing the store's interface.
    public class FakeStore : IOrderStore
    {
        public string All() => "";
    }
}
