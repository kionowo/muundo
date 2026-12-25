using System;
using System.Data;
using Shop.Web;

namespace Shop.Batch
{
    /// Background jobs.
    public class Job
    {
        private IDbConnection connection;

        public string Heading()
        {
            return new Page().Title();
        }

        public static void Run(Action done)
        {
            done();
        }
    }
}
