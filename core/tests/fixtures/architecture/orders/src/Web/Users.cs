namespace Shop.Web
{
    /// SQL in the web layer.
    public class Users
    {
        public string Count()
        {
            return "SELECT COUNT(*) FROM users";
        }
    }
}
