using Shop.Common;
using Shop.Service;

namespace Shop.Web
{
    /// The web layer, through the service.
    public partial class Page
    {
        public string Title() => "Shop";

        public static void OnDone() { }

        public string Orders() => new Catalog().List();

        public string Price(long cents) => Fmt.Money(cents);
    }
}
