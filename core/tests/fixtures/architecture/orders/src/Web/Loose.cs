namespace Shop.Web
{
    /// A store handed in as `dynamic`.
    public class Loose
    {
        public object Peek(dynamic store)
        {
            return store.All();
        }
    }
}
