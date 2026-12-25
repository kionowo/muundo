package body Lib is
   function Helper (X : Boolean) return Integer is
   begin
      if X then
         return 1;
      end if;
      return 0;
   end Helper;
end Lib;
