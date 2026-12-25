package Lib is
   type Base is tagged null record;

   --  Answer one when asked.
   function Helper (X : Boolean) return Integer;
end Lib;
