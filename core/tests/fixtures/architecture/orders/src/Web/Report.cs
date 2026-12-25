namespace Shop.Web
{
    /// No using: the store's name written out in full.
    public class Report
    {
        public int Total()
        {
            return Shop.Service.Store.OrderStore.Count();
        }
    }
}
