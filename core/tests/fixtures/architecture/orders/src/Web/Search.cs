using static Shop.Service.Store.OrderStore;

namespace Shop.Web
{
    /// A static using.
    public class Search
    {
        public int Hits()
        {
            return Count();
        }
    }
}
