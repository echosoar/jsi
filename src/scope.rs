use std::{collections::HashMap, cell::RefCell, rc::Rc};

use crate::{bytecode::ByteCode, value::{Value, ValueInfo}};
// 上下文环境
#[derive(Debug, Clone)]
pub struct Scope {
  pub id: i32,
  pub parent: Option<Rc<RefCell<Scope>>>,
  pub from: Option<Rc<RefCell<Scope>>>,
  pub childs: Vec<Rc<RefCell<Scope>>>,
  pub labels: Vec<String>,
  // 当前上下文的 this
  pub this: Option<Value>,
  pub is_function_scope: bool,
  variables: HashMap<String, VariableInfo>,
  pub function_call_args: Vec<ValueInfo>,
  // with 语句使用的对象，优先从该对象中查找变量
  pub with_object: Option<Value>,
}


#[derive(Debug, Clone)]
pub struct VariableInfo {
  pub value: Value,
  pub is_const: bool,
  pub bytecode: Vec<ByteCode>,
}

impl Scope {
  pub fn new() -> Scope {
    Scope {
      id: 0,
      childs: vec![],
      parent: None,
      from: None,
      this: None,
      labels: vec![],
      is_function_scope: false,
      variables: HashMap::new(),
      function_call_args: vec![],
      with_object: None,
    }
  }

  pub fn set_value(&mut self, name: String, value: Value, is_const: bool) {
    self.variables.insert(name, VariableInfo{value, is_const, bytecode: vec![]});
  }

  pub fn has_value(&self, name: &str) -> bool {
    self.variables.contains_key(name)
  }

  pub fn set_bytecode(&mut self, name: String, value: Value, is_const: bool, bytecode: Vec<ByteCode>) {
    self.variables.insert(name, VariableInfo{value, is_const, bytecode});
  }
}

pub fn get_value_info_and_scope(scope: Rc<RefCell<Scope>>, identifier: String) -> (Option<ValueInfo>, Rc<RefCell<Scope>>, bool) {
  // println!("get_value_and_scope: {:?} {:?}", identifier, scope);
  let s = scope.borrow();

  // with 语句：优先从 with_object 中查找属性
  if let Some(with_obj) = &s.with_object {
    match with_obj {
      Value::Object(obj) => {
        let obj_borrow = obj.borrow();
        let prop_value = obj_borrow.get_property_value(identifier.clone());
        if !matches!(prop_value, Value::Undefined) {
          let value_info = ValueInfo {
            name: Some(identifier.clone()),
            value: prop_value,
            is_const: false,
            reference: Some(with_obj.clone()),
            access_path: identifier.clone(),
          };
          return (Some(value_info), Rc::clone(&scope), false);
        }
      },
      _ => {}
    }
  }

  let value = s.variables.get(&identifier);
  if let Some(val) = value {
    let value_info = ValueInfo {
      name: Some(identifier.clone()),
      value: val.value.clone(),
      is_const: val.is_const,
      reference: Some(Value::Scope(Rc::clone(&scope))),
      access_path: identifier.clone(),
    };
    return (Some(value_info), Rc::clone(&scope), val.is_const)
  } else {
    // 先把 parent 克隆出来，然后 drop 借用，避免递归时的双重借用
    let parent = s.parent.clone();
    drop(s);
    if let Some(p) = parent {
      get_value_info_and_scope(p, identifier)
    } else {
      (None, scope, false)
    }
  }
}

pub fn get_value_and_scope(scope: Rc<RefCell<Scope>>, identifier: String) -> (Option<Value>, Rc<RefCell<Scope>>, bool) {
  let (value_info, scope, is_const) = get_value_info_and_scope(scope, identifier);
  if let Some(value_info) = value_info {
    return (Some(value_info.value), scope, is_const);
  }
  // 如果没有找到变量，返回 None
  (None, scope, false)
}

// 找到全局作用域（沿着 from 链向上查找）
// var 声明的变量应该添加到全局作用域（如果在函数外）或函数作用域（如果在函数内）
pub fn get_global_scope(scope: Rc<RefCell<Scope>>) -> Rc<RefCell<Scope>> {
  let current_scope = scope.borrow();
  if let Some(from) = &current_scope.from {
    get_global_scope(Rc::clone(from))
  } else {
    Rc::clone(&scope)
  }
}