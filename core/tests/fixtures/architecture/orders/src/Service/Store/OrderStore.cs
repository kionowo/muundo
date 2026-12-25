using System.Data;

namespace Shop.Service.Store
{
    /// The store: the one place allowed to write SQL and hold a connection.
    public class OrderStore : IOrderStore
    {
        private IDbConnection connection;

        public string All()
        {
            return "SELECT id, total FROM orders";
        }

        public static int Count()
        {
            return 0;
        }
    }

    public interface IOrderStore
    {
        string All();
    }

    public class Order
    {
        public long Cents;
    }

    public static class OrderExtensions
    {
        public static long Total(this Order order) => order.Cents;
    }
}
