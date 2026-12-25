using Store = Shop.Service.Store.OrderStore;

namespace Shop.Web
{
    /// A using alias.
    public class Alias
    {
        public int Hits()
        {
            return Store.Count();
        }
    }
}
