using Shop.Batch;

namespace Shop.Web
{
    /// The web layer hands the batch a callback.
    public class Schedule
    {
        public void Plan()
        {
            Job.Run(Page.OnDone);
        }
    }
}
