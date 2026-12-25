using Shop.Service.Store;

namespace Shop.Web
{
    /// An admin page that reached past the service.
    public class Admin
    {
        public string Everything()
        {
            return new OrderStore().All();
        }
    }
}
