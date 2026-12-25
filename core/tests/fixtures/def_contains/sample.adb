package body Sample is

   function Build_Key (Cfg : Coordinator; Methods_Key : String) return String is
      Parts_Hash : String := Digest (Methods_Key);
      Cache_Key  : String := Join (Cfg.Tenant_Id, Methods_Key, Parts_Hash);
   begin
      return Cache_Key;
   end Build_Key;

end Sample;
