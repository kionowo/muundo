using Shop.Service.Store;

namespace Shop.Web
{
    /// An extension method the store declares.
    public class Totals
    {
        public long Of(Order order)
        {
            return order.Total();
        }
    }
}
