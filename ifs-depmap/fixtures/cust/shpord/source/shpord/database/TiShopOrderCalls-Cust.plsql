-----------------------------------------------------------------------------
--  Logical unit: TiShopOrderCalls
--  Component:    SHPORD
-----------------------------------------------------------------------------
layer Cust;

-- Every call here names something IFS generates or the package declares.
PROCEDURE Ti_Generated_Members (
   order_no_ IN VARCHAR2 )
IS
   lines_ Shop_Order_Util_API.Receipt_Line_Arr;
   counts_ Shop_Order_Util_API.Line_Count_Tab;
BEGIN
   Shop_Order_API.Exist(order_no_);
   IF Shop_Order_API.Get_Objstate(order_no_) = Shop_Order_API.DB_RELEASED THEN
      Shop_Order_API.Close__(order_no_);
   END IF;
   Shop_Order_API.Release_Order__(order_no_);
   IF Shop_Order_Source_API.Decode('MANUF') IS NULL
      OR Shop_Order_Source_API.Exists_External_Db(Shop_Order_Source_API.DB_DUAL_PO_RECEIPT)
      OR Shop_Order_Source_API.Exist_All_Db(Shop_Order_Source_API.DB_PURCHASED__RAW_) IS NULL THEN
      NULL;
   END IF;
   IF Shop_Order_Util_API.Get_Receipt_Count(order_no_) > Shop_Order_Util_API.Max_Lines THEN
      NULL;
   END IF;
   -- Not indexed: nothing to check it against.
   Unknown_Component_API.Do_Something(order_no_);
END Ti_Generated_Members;

-- Misspelled names: each is reported, with the name it probably meant.
PROCEDURE Ti_Misspelled (
   order_no_ IN VARCHAR2 )
IS
BEGIN
   IF Shop_Order_API.Get_Objstat(order_no_) IS NULL THEN
      NULL;
   END IF;
   IF Shop_Order_Util_API.Get_Reciept_Count(order_no_) = Shop_Order_Source_API.DB_DUAL_P_O_RECEIPT THEN
      NULL;
   END IF;
   IF Shop_Order_Util_API.Local_Count IS NULL THEN
      NULL;
   END IF;
END Ti_Misspelled;

-- Packages renamed by DB_PACKAGE_NAME: the calls link, and only the misspelled one is reported.
PROCEDURE Ti_Renamed_Packages (
   note_id_ IN NUMBER )
IS
BEGIN
   App_Trace_SYS.Log_Text(Shop_Ord_Note_API.Get_Note_Text(note_id_));
   Shop_Ord_Note_API.Clear_Note(note_id_);
   IF Level_0_Plan_API.Get_Count > 0 THEN
      App_Trace_SYS.Log_Txt('done');
   END IF;
   App_Trace_SYS.Log_Text(App_Trace_SYS.service_);
END Ti_Renamed_Packages;

-- Columns: generated ones (objstate, objid, rowkey, rowstate) and Cust ones are known;
-- only the misspelled column and the derived one read from the table are reported.
PROCEDURE Ti_Columns
IS
   CURSOR get_orders IS
      SELECT so.order_no, so.objstate, so.objid, so.priority, t.rowkey, t.rowstate, so.need_dat
      FROM   shop_ord so, shop_order_tab t, (SELECT 1 n FROM dual) q
      WHERE  t.order_no = so.order_no
      AND    t.priority > 0
      AND    q.n = 1
      AND    EXISTS (SELECT 1 FROM shop_order_tab x WHERE x.part_no = so.part_no)
      -- The inner so (the table) has no priority; Oracle takes the outer so (the view).
      AND    so.order_no IN (SELECT so.order_no FROM shop_order_tab so WHERE so.priority > 0);
   CURSOR get_named IS
      WITH shop_ord AS (SELECT 1 anything FROM dual)
      SELECT s.anything FROM shop_ord s;
BEGIN
   NULL;
END Ti_Columns;
