use std::{cell::RefCell, rc::{Rc, Weak}};

use crate::{ast::Program, ast_node::{ArrayLiteral, AssignExpression, BinaryExpression, CallContext, CallExpression, ClassType, Declaration, Expression, ForStatement, ForInStatement, ForOfStatement, IdentifierLiteral, Keywords, NewExpression, ObjectLiteral, PostfixUnaryExpression, PrefixUnaryExpression, Statement, SwitchStatement, VariableFlag}, ast_token::Token, builtins::{array::create_array_from_values, console::create_console, function::{builtin_function, create_function, create_function_with_bytecode, get_builtin_function_name, get_function_this}, global::{bind_global, get_global_object, new_global_this, IS_GLOABL_OBJECT}, object::{create_object, Object, Property}, promise::create_promise_helper}, bytecode::{self, ByteCode, EByteCodeop}, constants::{GLOBAL_OBJECT_NAME_LIST, PROTO_PROPERTY_NAME}, error::{JSIError, JSIErrorType, JSIResult}, scope::{get_value_and_scope, get_value_info_and_scope, Scope}, value::{CallStatementOptions, Value, ValueInfo}};


use super::ast::AST;

// 循环中断处理结果
#[derive(Debug, Clone, Copy, PartialEq)]
enum LoopInterruptAction {
  Continue,           // 继续下一次循环
  Break,              // 退出当前循环
  BreakAndPropagate,  // 退出循环并向上传播中断
}

const ASYNC_RESUME_FUNCTION: &str = "[[AsyncResumeFunction]]";
const ASYNC_RESUME_THIS: &str = "[[AsyncResumeThis]]";
const ASYNC_RESUME_ARGUMENT_LENGTH: &str = "[[AsyncResumeArgumentLength]]";
const ASYNC_RESUME_ARGUMENT_PREFIX: &str = "[[AsyncResumeArgument]]";
const ASYNC_RESOLVE_FUNCTION: &str = "[[AsyncResolveFunction]]";
const ASYNC_REJECT_FUNCTION: &str = "[[AsyncRejectFunction]]";

fn create_await_suspend_error(promise: Value) -> JSIError {
  let mut err = JSIError::new(JSIErrorType::Await, String::from("async await suspended"), 0, 0);
  err.set_value(promise);
  err
}

fn call_function_value(ctx: &mut Context, function_value: &Value, argument: Value) -> JSIResult<Value> {
  if let Value::Function(function_define) = function_value {
    let func_name = get_builtin_function_name(ctx, function_define);
    let mut call_ctx = CallContext {
      ctx,
      this: Value::Undefined,
      reference: Some(Rc::downgrade(function_define)),
      func_name,
    };
    return call_ctx.call_function(Rc::clone(function_define), None, None, vec![argument]);
  }

  Ok(Value::Undefined)
}

fn create_async_resume_callback(
  ctx: &mut Context,
  function_define: Rc<RefCell<Object>>,
  call_this: Value,
  arguments: &Vec<Value>,
  resolve_fn: Value,
  reject_fn: Value,
) -> Value {
  let callback = builtin_function(ctx, String::from("async_resume"), 1f64, async_resume);

  if let Value::Function(callback_fn) = &callback {
    let mut callback_mut = callback_fn.borrow_mut();
    callback_mut.set_inner_property_value(ASYNC_RESUME_FUNCTION.to_string(), Value::Function(function_define));
    callback_mut.set_inner_property_value(ASYNC_RESUME_THIS.to_string(), call_this);
    callback_mut.set_inner_property_value(ASYNC_RESOLVE_FUNCTION.to_string(), resolve_fn);
    callback_mut.set_inner_property_value(ASYNC_REJECT_FUNCTION.to_string(), reject_fn);
    callback_mut.set_inner_property_value(ASYNC_RESUME_ARGUMENT_LENGTH.to_string(), Value::Number(arguments.len() as f64));

    for (index, argument) in arguments.iter().enumerate() {
      callback_mut.set_inner_property_value(format!("{}{}]]", ASYNC_RESUME_ARGUMENT_PREFIX, index), argument.clone());
    }
  }

  callback
}

fn async_resume(call_ctx: &mut CallContext, _args: Vec<Value>) -> JSIResult<Value> {
  let callback_fn = call_ctx.reference.as_ref().and_then(|reference| reference.upgrade()).expect("async resume callback error");

  let (function_value, call_this, resolve_fn, reject_fn, arguments) = {
    let callback_ref = callback_fn.borrow();
    let function_value = callback_ref.get_inner_property_value(ASYNC_RESUME_FUNCTION.to_string()).unwrap_or(Value::Undefined);
    let call_this = callback_ref.get_inner_property_value(ASYNC_RESUME_THIS.to_string()).unwrap_or(Value::Undefined);
    let resolve_fn = callback_ref.get_inner_property_value(ASYNC_RESOLVE_FUNCTION.to_string()).unwrap_or(Value::Undefined);
    let reject_fn = callback_ref.get_inner_property_value(ASYNC_REJECT_FUNCTION.to_string()).unwrap_or(Value::Undefined);
    let argument_length = callback_ref.get_inner_property_value(ASYNC_RESUME_ARGUMENT_LENGTH.to_string()).unwrap_or(Value::Number(0f64));

    let mut arguments = vec![];
    if let Value::Number(length) = argument_length {
      for index in 0..(length as usize) {
        let argument = callback_ref.get_inner_property_value(format!("{}{}]]", ASYNC_RESUME_ARGUMENT_PREFIX, index)).unwrap_or(Value::Undefined);
        arguments.push(argument);
      }
    }

    (function_value, call_this, resolve_fn, reject_fn, arguments)
  };

  let rerun_result = match function_value {
    Value::Function(function_define) => call_ctx.ctx.call_function_object(function_define, Some(call_this), None, arguments),
    _ => Ok(Value::Undefined),
  };

  match rerun_result {
    Ok(Value::Promise(promise)) => {
      let mut then_ctx = CallContext {
        ctx: call_ctx.ctx,
        this: Value::Promise(Rc::clone(&promise)),
        reference: None,
        func_name: String::from("then"),
      };
      Object::call(&mut then_ctx, String::from("then"), vec![resolve_fn, reject_fn])?;
    },
    Ok(value) => {
      call_function_value(call_ctx.ctx, &resolve_fn, value)?;
    },
    Err(err) => {
      let rejection_value = err.value.unwrap_or(Value::String(err.message));
      call_function_value(call_ctx.ctx, &reject_fn, rejection_value)?;
    }
  }

  Ok(Value::Undefined)
}

pub struct Context {
  pub global: Rc<RefCell<Object>>,
  pub strict: bool,
  scope: Rc<RefCell<Scope>>,
  pub cur_scope: Rc<RefCell<Scope>>,
  // 调用栈
  stack: Vec<ValueInfo>,
}

impl Context {
    pub fn new() -> Context {
      let scope = Rc::new(RefCell::new(Scope::new()));
      let cur_scope = Rc::clone(&scope);
      let global = new_global_this();
      let mut ctx = Context {
        global,
        strict: true,
        scope,
        cur_scope,
        stack: vec![],
      };
      bind_global(&mut ctx);
      ctx.init();
      return ctx;
    }

    pub fn set_strict(&mut self,strict: bool) {
      self.strict = strict;
    }

    // Pop the last value from stack (used for getting callback return values)
    pub fn pop_stack_value(&mut self) -> Value {
      if let Some(value_info) = self.stack.pop() {
        value_info.value
      } else {
        Value::Undefined
      }
    }
    
    // 运行一段 JS 代码
    pub fn run(&mut self, code: String) -> JSIResult<Value> {
      let program = self.parse(code)?;
      self.run_program(&program)
    }

    pub fn run_program(&mut self, program: &Program) -> JSIResult<Value> {
      self.call(program)
    }

    pub fn run_with_bytecode(&mut self, code: String) -> JSIResult<Value> {
      let program = self.parse(code)?;
      self.run_program_with_bytecode(&program)
    }

    pub fn run_program_with_bytecode(&mut self, program: &Program) -> JSIResult<Value> {
      self.run_with_bytecode_list(0, &program.bytecode)?;

      if self.stack.is_empty() {
        return Ok(Value::Undefined);
      }
      let result = self.stack.pop().unwrap();
      Ok(result.value)
    }

    pub fn run_with_bytecode_list(&mut self, cur_index: usize, bytecode: &[ByteCode]) -> JSIResult<Value> {
     
      let mut bytecode_index = cur_index;
      // for bytecode_item in bytecode.iter() {
      while bytecode_index < bytecode.len() {
        let cur_index = bytecode_index;
        let bytecode_item = &bytecode[cur_index];
        bytecode_index += 1;
        // println!("");
        // println!(">>>> cur_stack {:?} {:?} {:?}", self.stack.len(), self.stack.iter().map(|item| item.name.clone().unwrap_or(String::from(""))).collect::<Vec<String>>(), bytecode_item.op);
        // println!(">>>> cur_stack {:?} {:?}", self.stack, bytecode_item.op);
        match bytecode_item.op {
          EByteCodeop::OpUndefined => {
            self.stack.push(Value::Undefined.to_value_info());
          },
          EByteCodeop::OpNull => {
            self.stack.push(Value::Null.to_value_info());
          },
          EByteCodeop::OpTrue => {
            self.stack.push(Value::Boolean(true).to_value_info());
          },
          EByteCodeop::OpFalse => {
            self.stack.push(Value::Boolean(false).to_value_info());
          },
          EByteCodeop::OpString => {
            if let Some(arg) = bytecode_item.args.get(0).and_then(|arg| arg.as_string()) {
              self.stack.push(Value::String(arg.to_string()).to_value_info());
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("string arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpNumber => {
            if let Some(num) = bytecode_item.args.get(0).and_then(|arg| arg.as_number()) {
              self.stack.push(Value::Number(num).to_value_info());
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("number arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpArray => {
            let length = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_unsigned())
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("array length is invalid"), 0, 0))?;
            if length > self.stack.len() {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("array length is greater than stack length"), 0, 0));
            }
            let values = self.stack.drain(self.stack.len() - length..).map(|item| item.value).collect();
            let array = create_array_from_values(self, values);
            self.stack.push(array.to_value_info());
          },
          EByteCodeop::OpObject => {
            let property_count = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_unsigned())
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("object property count is invalid"), 0, 0))?;
            let object = create_object(self, ClassType::Object, None);
            if property_count * 2 > self.stack.len() {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("object property count exceeds stack length"), 0, 0));
            }
            // Pop key-value pairs from stack (in reverse order)
            // Stack order: [value, key, value, key, ...] (value pushed first during parsing)
            // We need to read them in pairs: items[i*2] is value, items[i*2+1] is key
            let items: Vec<ValueInfo> = self.stack.drain(self.stack.len() - property_count * 2..).collect();
            {
              let mut obj_mut = object.borrow_mut();
              for i in 0..property_count {
                let key = items[i * 2 + 1].value.to_string(self);
                let value = items[i * 2].value.clone();
                obj_mut.define_property(key, Property {
                  enumerable: true,
                  value,
                });
              }
            }
            self.stack.push(Value::Object(object).to_value_info());
          },
          EByteCodeop::OpScopePutVarInit | EByteCodeop::OpScopePutVar => {
            if let Some(arg) = bytecode_item.args.get(0).and_then(|arg| arg.as_string()) {
              // 获取栈顶的值
              let value = self.stack.pop().unwrap();
              let name = arg.to_string();
              // 设置到当前作用域
              // TODO: const
              (*self.cur_scope).borrow_mut().set_value(name, value.value, false);
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("variable name arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpScopeGetVar => {
            if let Some(arg) = bytecode_item.args.get(0).and_then(|arg| arg.as_string()) {
              // 获取当前作用域的值
              let name = arg.to_string();
              let (value, _, _) = get_value_info_and_scope(Rc::clone(&self.cur_scope), name.clone());
              if let Some(val) = value {
                self.stack.push(val);
              } else {
                return Err(JSIError::new(JSIErrorType::ReferenceError, format!("{} is not defined", name), 0, 0));
              }
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("variable name arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpGetProperty => {
            // 从栈中弹出一个值作为对象
            let object = self.stack.pop().unwrap();
            if let Some(property_name) = bytecode_item.args.get(0).and_then(|arg| arg.as_string()) {
              // 获取属性名
              let left = object.value;
              if left.is_equal_to(self, &Value::Null, true) {
                return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of null (reading '{}')", property_name), 0, 0))
              }
              if left.is_equal_to(self, &Value::Undefined, true) {
                return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of undefined (reading '{}')", property_name), 0, 0))
              }

              let left_clone = left.clone();
              let left_obj = left.to_object(self);
              let value = (*left_obj).borrow().get_value(property_name.to_string());
              let property_valueinfo = ValueInfo {
                is_const: false,
                value,
                name: Some(property_name.to_string()),
                access_path: format!("{}.{}", object.access_path, property_name),
                reference: Some(left_clone) 
              };
              self.stack.push(property_valueinfo);
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("property name arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpAssign => {
            let right = self.stack.pop().unwrap();
            let mut left = self.stack.pop().unwrap();
            left.set_value(self, right.value)?;
            // 将左值的值推入栈
            self.stack.push(left);
          },
          EByteCodeop::OpFuncStart => {
            let function_name = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_string())
              .unwrap_or("")
              .to_string();
            let function_bytecode = bytecode_item.args.get(1)
              .and_then(|arg| arg.as_code())
              .cloned()
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("function bytecode is missing"), 0, 0))?;
            let function = create_function_with_bytecode(self, function_name.clone(), vec![], function_bytecode, Rc::clone(&self.cur_scope));
            if function_name.is_empty() {
              self.stack.push(function.to_value_info());
            } else {
              self.cur_scope.borrow_mut().set_value(function_name, function, false);
            }
          },
          EByteCodeop::OpCall => {
            // 函数调用
            let mut args = vec![];
            // 从栈中弹出参数
            let arg_count = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_unsigned())
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("call argument count is invalid"), 0, 0))?;
            if arg_count > self.stack.len() {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("call args not enough"), 0, 0));
            }
            args  = self.stack.drain(self.stack.len() - arg_count..).collect();
              
            // 从栈中弹出函数
            if let Some(callee) = self.stack.pop() {
                match &callee.value {
                  Value::Function(function_object) => {
                    let mut reference = None;
                    if let Some(call_ref) = &callee.reference {
                      reference = call_ref.to_weak_rc_object();
                    }
                    let _ = self.call_function_with_bytecode(function_object.to_owned(), callee.reference, reference, args);
                  },
                  _ => {}
                }
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("call args not enough"), 0, 0));
            }
            
          },
          EByteCodeop::OpGetArg => {
            let argument_index = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_unsigned())
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("argument index is invalid"), 0, 0))?;
            let arg = self.cur_scope.borrow().function_call_args
              .get(argument_index)
              .cloned()
              .unwrap_or_else(|| Value::Undefined.to_value_info());
            self.stack.push(arg);
          },
          EByteCodeop::OpReturn => {
            // 从栈中弹出一个值作为返回值
            if self.stack.len() > 0 {
              // 中断执行
              return Ok(Value::Interrupt(Token::Return, Expression::Unknown));
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("return value is required"), 0, 0));
            }
          },
          EByteCodeop::OpIfFalse => {
            // 从栈顶获取一个数据，转换为布尔值
            let condition = self.stack.pop().unwrap();
            let bool_value = condition.value.to_boolean(self);
            if !bool_value {
              let target = bytecode_item.args.get(0)
                .and_then(|arg| arg.as_unsigned())
                .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("if false target is invalid"), 0, 0))?;
              bytecode_index = target;
            }
          },
          EByteCodeop::OpGoto => {
            let target = bytecode_item.args.get(0)
              .and_then(|arg| arg.as_unsigned())
              .ok_or_else(|| JSIError::new(JSIErrorType::SyntaxError, String::from("goto target is invalid"), 0, 0))?;
            bytecode_index = target;
          },
          EByteCodeop::OpAdd  | EByteCodeop::OpSub | EByteCodeop::OpMul | EByteCodeop::OpDiv |
          EByteCodeop::OpRemainder |
          EByteCodeop::OpEqual | EByteCodeop::OpNotEqual | EByteCodeop::OpStrictEqual | EByteCodeop::OpStrictNotEqual |
          EByteCodeop::OpLessThan | EByteCodeop::OpLessThanOrEqual | EByteCodeop::OpGreaterThan | EByteCodeop::OpGreaterThanOrEqual |
          EByteCodeop::OpLogicalAnd | EByteCodeop::OpLogicalOr |
          EByteCodeop::OpShiftLeft | EByteCodeop::OpShiftRight | EByteCodeop::OpUnsignedShiftRight |
          EByteCodeop::OpBitwiseOr | EByteCodeop::OpBitwiseXor | EByteCodeop::OpBitwiseAnd |
          EByteCodeop::OpIn | EByteCodeop::OpNullishCoalescing
           => {
            let right = self.stack.pop().unwrap();
            let left = self.stack.pop().unwrap();
            if let Some(result) = self.execute_number_binary_fast_path(&left.value, &right.value, &bytecode_item.op) {
              self.stack.push(result.to_value_info());
              continue;
            }
            let operator = match bytecode_item.op {
              EByteCodeop::OpAdd => Token::Plus,
              EByteCodeop::OpSub => Token::Subtract,
              EByteCodeop::OpMul => Token::Multiply,
              EByteCodeop::OpDiv => Token::Slash,
              EByteCodeop::OpRemainder => Token::Remainder,
              EByteCodeop::OpEqual => Token::Equal,
              EByteCodeop::OpNotEqual => Token::NotEqual,
              EByteCodeop::OpStrictEqual => Token::StrictEqual,
              EByteCodeop::OpStrictNotEqual => Token::StrictNotEqual,
              EByteCodeop::OpLessThan => Token::Less,
              EByteCodeop::OpLessThanOrEqual => Token::LessOrEqual,
              EByteCodeop::OpGreaterThan => Token::Greater,
              EByteCodeop::OpGreaterThanOrEqual => Token::GreaterOrEqual,
              EByteCodeop::OpLogicalAnd => Token::LogicalAnd,
              EByteCodeop::OpLogicalOr => Token::LogicalOr,
              EByteCodeop::OpShiftLeft => Token::ShiftLeft,
              EByteCodeop::OpShiftRight => Token::ShiftRight,
              EByteCodeop::OpUnsignedShiftRight => Token::UnsignedShiftRight,
              EByteCodeop::OpBitwiseOr => Token::Or,
              EByteCodeop::OpBitwiseXor => Token::ExclusiveOr,
              EByteCodeop::OpBitwiseAnd => Token::And,
              EByteCodeop::OpIn => Token::In,
              EByteCodeop::OpNullishCoalescing => Token::NullishCoalescing,
              _ => {
                return Err(JSIError::new(JSIErrorType::SyntaxError, format!("Unsupported bytecode operation: {:?}", bytecode_item.op), 0, 0));
              }
            };
            if let Some(result) = self.execute_basic_binary_values(&left.value, &right.value, &operator) {
              self.stack.push(result?.to_value_info());
              continue;
            }
            let result = self.execute_binary_expression(&BinaryExpression {
              left: Box::new(Expression::Value(Box::new(left.value))),
              right: Box::new(Expression::Value(Box::new(right.value))),
              operator,
            })?;
            self.stack.push(result.to_value_info());
          },
          EByteCodeop::OpPrefixUnary => {
            if let Some(arg) = bytecode_item.args.get(0).and_then(|arg| arg.as_string()) {
              // 执行一元运算
              let result = self.execute_prefix_unary_bytecode(arg);
              self.stack.push(result);
            } else {
              return Err(JSIError::new(JSIErrorType::SyntaxError, String::from("prefix unary arg is required"), 0, 0));
            }
          },
          EByteCodeop::OpWithEnter => {
            // 从栈顶弹出对象
            if let Some(object_value) = self.stack.pop() {
              // 确保是对象类型
              match object_value.value {
                Value::Object(_) => {},
                _ => {
                  // 非对象类型，抛出 TypeError
                  return Err(JSIError::new(JSIErrorType::TypeError, String::from("with statement requires an object"), 0, 0));
                }
              }
              // 创建新的 with 作用域
              let new_scope = Rc::new(RefCell::new(Scope::new()));
              {
                let mut new_scope_mut = new_scope.borrow_mut();
                new_scope_mut.parent = Some(Rc::clone(&self.cur_scope));
                new_scope_mut.from = Some(Rc::clone(&self.cur_scope));
                new_scope_mut.with_object = Some(object_value.value.clone());
              }
              self.cur_scope = new_scope;
            } else {
              return Err(JSIError::new(JSIErrorType::TypeError, String::from("with statement requires an object"), 0, 0));
            }
          },
          EByteCodeop::OpWithLeave => {
            // 离开 with 作用域，恢复父作用域
            let parent = {
              let cur = self.cur_scope.borrow();
              cur.from.clone()
            };
            if let Some(parent_scope) = parent {
              self.cur_scope = parent_scope;
            }
          },
          _ => {
            return Err(JSIError::new(JSIErrorType::SyntaxError, format!("Unsupported bytecode operation: {:?}", bytecode_item.op), 0, 0));
          }
        }
      }
      return Ok(Value::Undefined);

    }

    fn execute_basic_binary_values(&mut self, left: &Value, right: &Value, operator: &Token) -> Option<JSIResult<Value>> {
      let result = match operator {
        Token::Equal => Ok(Value::Boolean(left.is_equal_to(self, right, false))),
        Token::NotEqual => Ok(Value::Boolean(!left.is_equal_to(self, right, false))),
        Token::StrictEqual => Ok(Value::Boolean(left.is_equal_to(self, right, true))),
        Token::StrictNotEqual => Ok(Value::Boolean(!left.is_equal_to(self, right, true))),
        Token::Plus | Token::Subtract | Token::Multiply | Token::Slash | Token::Remainder => {
          if left.is_nan() || right.is_nan() {
            return Some(Ok(Value::NAN));
          }
          if operator == &Token::Plus && (left.is_string() || right.is_string()) {
            return Some(Ok(Value::String(left.to_string(self) + right.to_string(self).as_str())));
          }
          if operator == &Token::Slash && left.is_infinity() && right.is_infinity() {
            return Some(Ok(Value::NAN));
          }
          Ok(self.execute_number_operator_expression(left, right, operator))
        },
        Token::Less | Token::Greater | Token::LessOrEqual | Token::GreaterOrEqual => {
          self.execute_compare_operator_expression(left, right, operator)
        },
        Token::ShiftLeft | Token::ShiftRight | Token::UnsignedShiftRight
        | Token::Or | Token::ExclusiveOr | Token::And => {
          Ok(self.execute_bitwise_expression(left, right, operator))
        },
        Token::LogicalAnd => {
          Ok(if !left.to_boolean(self) { left.clone() } else { right.clone() })
        },
        Token::LogicalOr => {
          Ok(if left.to_boolean(self) { left.clone() } else { right.clone() })
        },
        Token::NullishCoalescing => {
          Ok(if matches!(left, Value::Null | Value::Undefined) { right.clone() } else { left.clone() })
        },
        _ => return None,
      };
      Some(result)
    }

    fn execute_number_binary_fast_path(&self, left: &Value, right: &Value, operator: &EByteCodeop) -> Option<Value> {
      let (Value::Number(left), Value::Number(right)) = (left, right) else {
        return None;
      };

      if matches!(operator,
        EByteCodeop::OpAdd | EByteCodeop::OpSub | EByteCodeop::OpMul |
        EByteCodeop::OpDiv | EByteCodeop::OpRemainder) && (left.is_nan() || right.is_nan()) {
        return Some(Value::NAN);
      }

      let result = match operator {
        EByteCodeop::OpAdd => Value::Number(left + right),
        EByteCodeop::OpSub => Value::Number(left - right),
        EByteCodeop::OpMul => Value::Number(left * right),
        EByteCodeop::OpDiv => {
          if left.is_infinite() && right.is_infinite() {
            Value::NAN
          } else {
            Value::Number(left / right)
          }
        },
        EByteCodeop::OpRemainder => Value::Number(left % right),
        EByteCodeop::OpEqual | EByteCodeop::OpStrictEqual => Value::Boolean(left == right),
        EByteCodeop::OpNotEqual | EByteCodeop::OpStrictNotEqual => Value::Boolean(left != right),
        EByteCodeop::OpLessThan => Value::Boolean(left < right),
        EByteCodeop::OpLessThanOrEqual => Value::Boolean(left <= right),
        EByteCodeop::OpGreaterThan => Value::Boolean(left > right),
        EByteCodeop::OpGreaterThanOrEqual => Value::Boolean(left >= right),
        EByteCodeop::OpLogicalAnd => {
          if *left != 0.0 && !left.is_nan() { Value::Number(*right) } else { Value::Number(*left) }
        },
        EByteCodeop::OpLogicalOr => {
          if *left != 0.0 && !left.is_nan() { Value::Number(*left) } else { Value::Number(*right) }
        },
        EByteCodeop::OpShiftLeft => Value::Number(((*left as i32) << (*right as u32 & 31)) as f64),
        EByteCodeop::OpShiftRight => Value::Number(((*left as i32) >> (*right as u32 & 31)) as f64),
        EByteCodeop::OpUnsignedShiftRight => Value::Number(((*left as i32 as u32) >> (*right as u32 & 31)) as f64),
        EByteCodeop::OpBitwiseOr => Value::Number((*left as i32 | *right as i32) as f64),
        EByteCodeop::OpBitwiseXor => Value::Number((*left as i32 ^ *right as i32) as f64),
        EByteCodeop::OpBitwiseAnd => Value::Number((*left as i32 & *right as i32) as f64),
        EByteCodeop::OpNullishCoalescing => Value::Number(*left),
        _ => return None,
      };
      Some(result)
    }

    pub fn dump_byte_code(&mut self, code: String) -> JSIResult<String> {
      let program = self.parse(code)?;
      let bytecode = program.bytecode;
      // 遍历 bytecode，生成文本
      let mut result = String::new();
      for (_, byte) in bytecode.iter().enumerate() {
       // 如果 arg 有值
        if let Some(arg) = byte.args.get(0) {
          result.push_str(&format!("{} {}\n", byte.op.to_string(), arg));
        } else {
          result.push_str(&format!("{}\n", byte.op.to_string()));
        }
      }
      Ok(result)
    }

    // 运行一段 JS 代码
    pub fn parse(&mut self, code: String) -> JSIResult<Program> {
      let mut ast = AST::new(code);
      ast.set_strict(self.strict);
      ast.parse()
    }


    fn call(&mut self, program: &Program) -> JSIResult<Value> {
      let block_result = self.call_block(&program.declarations, &program.body)?;
      Ok(block_result.1)
    }

    fn call_block(&mut self, declarations: &Vec<Declaration>, body: &Vec<Statement>) -> JSIResult<(Value, Value, Value)> {
       // 绑定函数声明
       for declaration in declarations.iter() {
        match  declaration {
            Declaration::Function(function_statement) => {
              let function = create_function(self, &function_statement, Rc::clone(&self.cur_scope));
             (*self.cur_scope).borrow_mut().set_value(function_statement.name.literal.clone(), function, false)
            }
        };
      }
      // 函数声明需要添加 prototype、constrctor、__proto__
      // 绑定变量声明
      // 执行 statement
      // result_value 是 block 的返回值
      let mut result_value = Value::Undefined;
      let mut last_statement_value = Value::Undefined;
      // 中断，类似于 break 、continue 等
      let mut interrupt = Value::Undefined;
      for statement in body.iter() {
        let call_options = CallStatementOptions {
          label: None,
        };
        self.call_statement(statement, &mut result_value, &mut last_statement_value, &mut interrupt, call_options)?;
        if !interrupt.is_equal_to(self, &Value::Undefined, true) {
          // 如果是 return，那么 block 的返回值(result_value) 在处理 return 时已经赋值了
          break;
        }
      }
      Ok((result_value, last_statement_value, interrupt))
    }

    fn call_statement(&mut self, statement: &Statement, result_value: &mut Value, last_statement_value: &mut Value, interrupt: &mut Value, call_options: CallStatementOptions) -> JSIResult<bool> {
      match statement {
        Statement::Var(var_statement) => {
          // var_statement.flag 是 var 还是 let，在上层调用链路中处理
          for variable in var_statement.list.iter() {
            if let Expression::Var(let_var) = variable {
              let name = let_var.name.clone();
              let mut value = self.execute_expression(&let_var.initializer)?;
              value.bind_name(name.clone());
              (*last_statement_value) = value.clone();
              // var 声明应该添加到全局作用域（函数外）或函数作用域（函数内）
              // let/const 声明应该添加到当前块作用域
              if var_statement.flag == VariableFlag::Var {
                let global_scope = crate::scope::get_global_scope(Rc::clone(&self.cur_scope));
                global_scope.borrow_mut().set_value(name, value, false);
              } else {
                (*self.cur_scope).borrow_mut().set_value(name, value, var_statement.flag == VariableFlag::Const);
              }
            }
          }
          Ok(true)
        },
        Statement::Expression(expression) => {
          (*last_statement_value) = self.execute_expression(&expression.expression)?;
          Ok(true)
        },
        Statement::Return(return_statement) => {
          let result = self.execute_expression(&return_statement.expression)?;
          (*result_value) = result;
          (*last_statement_value) = result_value.clone();
          (*interrupt) = Value::Interrupt(Token::Return, Expression::Unknown);
          Ok(true)
        },
        Statement::Function(_) => {
          // skip, 因为函数声明前置了
          Ok(true)
        },
        Statement::If(if_statement) => {
          let condition = self.execute_expression(&if_statement.condition)?;
          let call_options = CallStatementOptions {
            label: None,
          };
          if condition.to_boolean(self) {
            if let Statement::Unknown = *if_statement.then_statement {
              // no then
            } else {
              self.call_statement(&if_statement.then_statement, result_value, last_statement_value, interrupt, call_options)?;
            }
          } else {
            if let Statement::Unknown = *if_statement.else_statement {
              // no else
            } else {
              self.call_statement(&if_statement.else_statement, result_value, last_statement_value, interrupt, call_options)?;
            }
          }
          Ok(true)
        },
        Statement::Label(label_statement) => {
          let call_options = CallStatementOptions {
            label: Some(label_statement.label.literal.clone()),
          };
          self.cur_scope.borrow_mut().labels.push(label_statement.label.literal.clone());
          self.call_statement(&label_statement.statement, result_value, last_statement_value, interrupt, call_options)?;
          self.cur_scope.borrow_mut().labels.pop();
          Ok(true)
        },
        Statement::For(for_statment) => {
          self.execute_for(for_statment, result_value, last_statement_value, interrupt, call_options)
        },
        Statement::ForIn(for_in_statement) => {
          self.execute_for_in(for_in_statement, result_value, last_statement_value, interrupt, call_options)
        },
        Statement::ForOf(for_of_statement) => {
          self.execute_for_of(for_of_statement, result_value, last_statement_value, interrupt, call_options)
        },
        Statement::While(for_statment) => {
          self.execute_for(for_statment, result_value, last_statement_value, interrupt, call_options)
        },
        Statement::Switch(switch_statement) => {
          self.execute_switch(switch_statement, result_value, last_statement_value, interrupt, call_options)
        },
        Statement::Try(try_statement) => {
          self.switch_scope(Some(Rc::clone(&self.cur_scope)));
          let result = self.call_block(&vec![], &try_statement.body.statements);
          self.close_scope();
          if let Ok(value) = &result {
            (*result_value) = value.0.clone();
            (*last_statement_value) = value.1.clone();
            (*interrupt) = value.2.clone();
          } else if let Err(err) = &result {
            if let Some(catch) = &try_statement.catch {
              self.switch_scope(Some(Rc::clone(&self.cur_scope)));
              if let Some(error_decl) =&catch.declaration {
                // 如果 throw 有显式的值，直接使用该值而不包装成对象
                let catch_value = if let Some(throw_value) = &err.value {
                  throw_value.clone()
                } else {
                  let err_obj = err.to_error_object(self);
                  Value::Object(err_obj)
                };
                (*self.cur_scope).borrow_mut().set_value(error_decl.literal.clone(), catch_value, false);
              }
              let result = self.call_block(&vec![], &catch.body.statements)?;
              (*result_value) = result.0;
              (*last_statement_value) = result.1;
              (*interrupt) = result.2;
              self.close_scope();
            }
          }
          // TODO: finaly
          
          Ok(true)
        },
        Statement::Throw(throw) => {
          let throw_value = self.execute_expression(&throw.expression)?;
          let mut err = JSIError::new(JSIErrorType::Unknown, format!(""), 0, 0);
          err.set_value(throw_value);
          Err(err)
        },
        Statement::Block(block) => {
          self.switch_scope(Some(Rc::clone(&self.cur_scope)));
          let result = self.call_block(&vec![], &block.statements)?;
          (*result_value) = result.0;
          (*interrupt) = result.2;
          self.close_scope();
          Ok(true)
        },
        Statement::Break(break_statement) => {
          if let Some(label) = &break_statement.label {
            let label_exists = self.cur_scope.borrow_mut().labels.contains(&label.literal);
            if !label_exists {
              // TODO: throw error label not exists
            }
            (*interrupt) = Value::Interrupt(Token::Break,Expression::Identifier(IdentifierLiteral {literal: label.literal.clone()}));
          } else {
            (*interrupt) = Value::Interrupt(Token::Break, Expression::Unknown);
          }
          Ok(true)
        },
        Statement::Continue(continue_statement) => {
          if let Some(label) = &continue_statement.label {
            let label_exists = self.cur_scope.borrow_mut().labels.contains(&label.literal);
            if !label_exists {
              // TODO: throw error label not exists
            }
            (*interrupt) = Value::Interrupt(Token::Continue,Expression::Identifier(IdentifierLiteral {literal: label.literal.clone()}));
          } else {
            (*interrupt) = Value::Interrupt(Token::Continue, Expression::Unknown);
          }
          Ok(true)
        },
        Statement::With(with_statement) => {
          // 计算对象表达式的值
          let obj_value = self.execute_expression(&with_statement.object)?;
          // 创建新的作用域，用于 with 语句
          let new_scope = Rc::new(RefCell::new(Scope::new()));
          {
            let mut new_scope_mut = new_scope.borrow_mut();
            new_scope_mut.parent = Some(Rc::clone(&self.cur_scope));
            new_scope_mut.from = Some(Rc::clone(&self.cur_scope));
            new_scope_mut.with_object = Some(obj_value);
          }
          // 切换到新作用域
          let old_scope = self.cur_scope.clone();
          self.cur_scope = new_scope;
          // 执行 body
          let result = self.call_statement(&with_statement.body, result_value, last_statement_value, interrupt, call_options);
          // 恢复旧作用域
          self.cur_scope = old_scope;
          result
        },
        _ => {
          Err(JSIError::new(JSIErrorType::Unknown, format!("unknown statement: {:?}", statement), 0, 0))
        }
      }
    }

    fn execute_expression(&mut self, expression: &Expression) -> JSIResult<Value> {
      let expr = self.execute_expression_info(expression)?;
      Ok(expr.value)
    }

    fn execute_expression_info(&mut self, expression: &Expression) -> JSIResult<ValueInfo> {
      // println!("expression: {:?}", expression);
      match expression {
        Expression::Value(valuebox) => {
          let value = *valuebox.clone();
          Ok(ValueInfo { is_const: false, value, name: None, access_path: String::from(""), reference: None })
        },
        Expression::Binary(binary) => {
          Ok(ValueInfo { is_const: false, value:self.execute_binary_expression(binary)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::PrefixUnary(expr) => {
          Ok(ValueInfo { is_const: false, value: self.execute_prefix_unary_expression(expr)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::PostfixUnary(expr) => {
          Ok(ValueInfo { is_const: false, value: self.execute_postfix_unary_expression(expr)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::Call(call) => {
          Ok(ValueInfo { is_const: false, value: self.execute_call_expression(call)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::Object(object) => {
          Ok(ValueInfo { is_const: false, value: self.new_object(object)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::Array(array) => {
          Ok(ValueInfo { is_const: false, value: self.new_array(array)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::Function(function_declaration) => {
          let func = create_function(self, function_declaration, Rc::clone(&self.cur_scope));
          Ok(ValueInfo { is_const: false, value: func, name: None, access_path: String::from(""), reference: None })
        },
        Expression::PropertyAccess(property_access) => {
          // expression.name
          let left_info = self.execute_expression_info(&property_access.expression)?;
          let left = left_info.value;
          if left.is_equal_to(self, &Value::Null, true) {
            return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of null (reading '{}')", property_access.name.literal), 0, 0))
          }
          if left.is_equal_to(self, &Value::Undefined, true) {
            return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of undefined (reading '{}')", property_access.name.literal), 0, 0))
          }
          let right = &property_access.name.literal;

          // 特殊处理原始字符串的 length 属性
          if right == "length" {
            match &left {
              Value::String(str) => {
                return Ok(ValueInfo { is_const: false, value: Value::Number(str.len() as f64), name: Some(right.clone()), access_path: format!("{}.{}", left_info.access_path, property_access.name.literal), reference: Some(left) });
              },
              Value::StringObj(str_obj) => {
                let inner_value = str_obj.borrow().get_inner_property_value(String::from("value"));
                if let Some(Value::String(str)) = inner_value {
                  return Ok(ValueInfo { is_const: false, value: Value::Number(str.len() as f64), name: Some(right.clone()), access_path: format!("{}.{}", left_info.access_path, property_access.name.literal), reference: Some(left) });
                }
              },
              _ => {}
            }
          }

          let left_clone = left.clone();
          let left_obj = left.to_object(self);
          let value = (*left_obj).borrow().get_value(right.clone());
          Ok(ValueInfo { is_const: false, value, name: Some(right.clone()), access_path: format!("{}.{}", left_info.access_path, property_access.name.literal), reference: Some(left_clone) })
        },
        Expression::ComputedPropertyName(property_name) => {
          Ok(ValueInfo { is_const: false, value: self.execute_expression(&property_name.expression)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::ElementAccess(element_access) => {
          // expression[argument]
          let left = self.execute_expression(&element_access.expression)?;
          
          let left_obj = left.to_object(self);
          let right = self.execute_expression(&element_access.argument)?.to_string(self);
          if left.is_equal_to(self, &Value::Null, true) {
            return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of null (reading '{}')", right), 0, 0))
          }
          if left.is_equal_to(self, &Value::Undefined, true) {
            return Err(JSIError::new( JSIErrorType::TypeError, format!("Cannot read properties of undefined (reading '{}')", right), 0, 0))
          }
          let value = (*left_obj).borrow().get_value(right.clone());
          Ok(ValueInfo { is_const: false, value, name: Some(right.clone()),  access_path: String::from(""),reference: Some(Value::Object(left_obj)) })
        },
        Expression::Conditional(condition) => {
          let condition_res = self.execute_expression(&condition.condition)?;
          let value = if condition_res.to_boolean(self) {
            self.execute_expression(&condition.when_true)?
          } else {
            self.execute_expression(&condition.when_false)?
          };
          Ok(ValueInfo { is_const: false, value, name: None,  access_path: String::from(""), reference: None })
        },
        Expression::Identifier(identifier) => {
          let name = identifier.literal.clone();
          let (value, scope, is_const) = get_value_and_scope(Rc::clone(&self.cur_scope), name.clone());
          if let Some(val) = value {
            Ok(ValueInfo { is_const, value: val, name: Some(name.clone()),  access_path: name.clone(),reference: Some(Value::Scope(Rc::clone(&scope))) })
          } else {
            Err(JSIError::new(JSIErrorType::ReferenceError, format!("{} is not defined", name), 0, 0))
          }
        },
        Expression::Assign(assign) => {
          Ok(ValueInfo { is_const: false, value: self.execute_assign_expression(assign)?, name: None, access_path: String::from(""), reference: None })
        },
        Expression::String(string) => {
          Ok(ValueInfo {is_const: false, value: Value::String(string.value.clone()), name: None, access_path: string.value.clone(), reference: None })
        },
        Expression::TemplateLiteral(template) => {
          let mut strings: Vec<String> = vec![];
          for span in template.spans.iter() {
            let value = self.execute_expression(span)?;
            strings.push(value.to_string(self));
          }
          let string = strings.join("");
          Ok(ValueInfo {is_const: false, value: Value::String(string.clone()), name: None, access_path:string, reference: None })
        },
        Expression::Number(number) => {
          Ok(ValueInfo {is_const: false, value: Value::Number(number.value.clone()), name: None, access_path: number.literal.clone(), reference: None })
        },
        Expression::New(new_object) => {
          Ok(ValueInfo { is_const: false, value: self.execute_new_expression(new_object)?, name: None, access_path: String::from(""),reference: None })
        },
        Expression::Keyword(keyword) => {
          Ok(ValueInfo {
            is_const: false,
            value: match *keyword {
              Keywords::False => Value::Boolean(false),
              Keywords::True => Value::Boolean(true),
              Keywords::Null => Value::Null,
              Keywords::This => {
                let scope = self.cur_scope.borrow();
                if let Some(this) = &scope.this {
                  this.clone()
                } else {
                  Value::Undefined
                }
              },
              _ => Value::Undefined,
            },
            name: None,
            reference: None,
            access_path: keyword.to_string(),
          })
        },
        Expression::Group(group) => {
          self.execute_expression_info(&group.expression)
        },
        Expression::Sequence(sequence) => {
          let mut last_result = ValueInfo {
            is_const: false,
            value: Value::Undefined,
            name: None,
            reference: None,
            access_path: String::from(""),
          };
          for expr in sequence.expressions.iter() {
            last_result = self.execute_expression_info(&expr)?;
          }
          Ok(last_result)
        },
        _ => {
          Err(JSIError::new(JSIErrorType::Unknown, format!("expression unsupported {:?}", expression), 0, 0))
        },
      }
    }

    // 执行基础四则运算
    fn execute_binary_expression(&mut self, expression: &BinaryExpression) -> JSIResult<Value> {
      let left = self.execute_expression(expression.left.as_ref())?;
      // 逻辑运算 左值
      if expression.operator == Token::LogicalAnd {
        // false &&
        if !left.to_boolean(self) {
          return Ok(left);
        }
      } else if expression.operator == Token::LogicalOr {
        // true ||
        if left.to_boolean(self) {
          return Ok(left);
        }
      }

      let right = self.execute_expression(expression.right.as_ref())?;

      if let Some(result) = self.execute_basic_binary_values(&left, &right, &expression.operator) {
        return result;
      }

      // 逻辑运算 右值
      if expression.operator == Token::LogicalAnd || expression.operator == Token::LogicalOr {
        return Ok(right);
      }
      match expression.operator {
        Token::Equal => {
          return Ok(Value::Boolean(left.is_equal_to(self, &right, false)));
        },
        Token::NotEqual => {
          return Ok(Value::Boolean(!left.is_equal_to(self, &right, false)));
        },
        Token::StrictEqual => {
          return Ok(Value::Boolean(left.is_equal_to(self, &right, true)));
        },
        Token::StrictNotEqual => {
          return Ok(Value::Boolean(!left.is_equal_to(self, &right, true)));
        },
        Token::Plus | Token::Subtract | Token::Multiply | Token::Slash |Token::Remainder => {
          // 数字处理
          if left.is_nan() || right.is_nan() {
            return Ok(Value::NAN);
          }
          
          // 加法的特殊处理
          if expression.operator == Token::Plus {
            // 如果有一个是字符串，那就返回字符串
            if left.is_string() || right.is_string() {
              return Ok(Value::String(left.to_string(self) + right.to_string(self).as_str()));
            }
          }

          // 除法的特殊处理
          if expression.operator == Token::Slash {
            if left.is_infinity() && right.is_infinity() {
              return Ok(Value::NAN);
            }
          }

          // 计算数字运算
          // TODO: JSIResult
          Ok(self.execute_number_operator_expression(&left, &right, &expression.operator))
        },
        Token::Less | Token::Greater | Token::LessOrEqual | Token::GreaterOrEqual => {
          self.execute_compare_operator_expression(&left, &right, &expression.operator)
        },
        Token::ShiftLeft | Token::ShiftRight | Token::UnsignedShiftRight
        | Token::Or | Token::ExclusiveOr | Token::And => {
          Ok(self.execute_bitwise_expression(&left, &right, &expression.operator))
        },
        Token::In => {
          let key = left.to_string(self);
          // in 运算符需要遍历原型链
          fn has_property_in_chain(ctx: &mut Context, obj_rc: Rc<RefCell<Object>>, key: &str) -> bool {
            if obj_rc.borrow().property.contains_key(key) {
              return true;
            }
            // 检查原型链 - 通过 __proto__ 属性获取
            let proto = obj_rc.borrow().get_inner_property_value(crate::constants::PROTO_PROPERTY_NAME.to_string());
            let current_proto: Option<Rc<RefCell<Object>>> = match proto {
              Some(Value::RefObject(weak)) => {
                if let Some(obj_rc) = weak.upgrade() {
                  Some(obj_rc)
                } else {
                  None
                }
              },
              Some(Value::Object(obj_rc)) => Some(obj_rc),
              _ => None,
            };
            if let Some(proto_rc) = current_proto {
              return has_property_in_chain(ctx, proto_rc, key);
            }
            false
          }
          match &right {
            Value::Object(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::Array(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::Function(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::Promise(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::StringObj(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::NumberObj(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::BooleanObj(obj_rc) => {
              Ok(Value::Boolean(has_property_in_chain(self, Rc::clone(obj_rc), &key)))
            },
            Value::RefObject(weak) => {
              if let Some(obj_rc) = weak.upgrade() {
                Ok(Value::Boolean(has_property_in_chain(self, obj_rc, &key)))
              } else {
                Ok(Value::Boolean(false))
              }
            },
            _ => Err(JSIError::new(JSIErrorType::TypeError, format!("Cannot use 'in' operator to search for '{}' in non-object", key), 0, 0)),
          }
        },
        Token::Instanceof => {
          // instanceof 运算符：检查左值的原型链是否包含右值的 prototype
          // 左值必须是对象，右值必须是函数（构造函数）
          let left_obj = match &left {
            Value::Object(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::Array(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::Function(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::Promise(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::StringObj(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::NumberObj(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::BooleanObj(obj_rc) => Some(Rc::clone(obj_rc)),
            Value::RefObject(weak) => {
              if let Some(obj_rc) = weak.upgrade() {
                Some(obj_rc)
              } else {
                None
              }
            },
            _ => None,
          };

          if left_obj.is_none() {
            return Ok(Value::Boolean(false));
          }

          let left_obj = left_obj.unwrap();

          // 获取右值（构造函数）的 prototype
          let right_prototype = match &right {
            Value::Object(obj_rc) => obj_rc.borrow().prototype.clone(),
            Value::Function(obj_rc) => obj_rc.borrow().prototype.clone(),
            Value::RefObject(weak) => {
              if let Some(obj_rc) = weak.upgrade() {
                obj_rc.borrow().prototype.clone()
              } else {
                None
              }
            },
            _ => None,
          };

          if right_prototype.is_none() {
            return Err(JSIError::new(JSIErrorType::TypeError, "Right-hand side of 'instanceof' is not an object".to_string(), 0, 0));
          }

          let right_prototype = right_prototype.unwrap();

          // 检查左值的原型链
          // 获取左值的 __proto__（原型链起点）
          let left_proto = left_obj.borrow().get_inner_property_value(crate::constants::PROTO_PROPERTY_NAME.to_string());

          let mut current_proto: Option<Rc<RefCell<Object>>> = match left_proto {
            Some(Value::RefObject(weak)) => {
              if let Some(obj_rc) = weak.upgrade() {
                Some(obj_rc)
              } else {
                None
              }
            },
            Some(Value::Object(obj_rc)) => Some(obj_rc),
            _ => None,
          };

          while let Some(proto) = current_proto {
            // 检查当前原型是否等于右值的 prototype
            let proto_rc = Rc::clone(&proto);
            let right_proto_rc = Rc::clone(&right_prototype);
            if proto_rc.borrow().get_id() == right_proto_rc.borrow().get_id() {
              return Ok(Value::Boolean(true));
            }
            // 继续向上查找原型链
            let next_proto = proto_rc.borrow().get_inner_property_value(crate::constants::PROTO_PROPERTY_NAME.to_string());
            current_proto = match next_proto {
              Some(Value::RefObject(weak)) => {
                if let Some(obj_rc) = weak.upgrade() {
                  Some(obj_rc)
                } else {
                  None
                }
              },
              Some(Value::Object(obj_rc)) => Some(obj_rc),
              _ => None,
            };
          }

          Ok(Value::Boolean(false))
        },
        Token::NullishCoalescing => {
          match &left {
            Value::Null | Value::Undefined => Ok(right),
            _ => Ok(left),
          }
        },
        _ =>  {
          Err(JSIError::new(JSIErrorType::Unknown, format!("unsupport binary {:?}", expression), 0, 0))
        }
      }

    }

    // 执行数字运算表达式
    fn execute_number_operator_expression(&mut self, left: &Value, right: &Value, operator: &Token) -> Value {
      let left_number: f64;
      let right_number: f64;
      if let Some(num) = left.to_number(self) {
        left_number = num;
      } else {
        return Value::NAN;
      }
      if let Some(num) = right.to_number(self) {
        right_number = num;
      } else {
        return Value::NAN;
      }
      match operator {
        Token::Plus => Value::Number(left_number + right_number),
        Token::Subtract => Value::Number(left_number - right_number),
        Token::Multiply => Value::Number(left_number * right_number),
        Token::Slash => Value::Number(left_number / right_number),
        Token::Remainder => Value::Number(left_number % right_number),
        _=> Value::NAN,
      }
    }

    // 执行位运算表达式 << >> >>> | ^ &
    fn execute_bitwise_expression(&mut self, left: &Value, right: &Value, operator: &Token) -> Value {
      let left_i = left.to_number(self).unwrap_or(0.0) as i32;
      let right_u = right.to_number(self).unwrap_or(0.0) as u32 & 31;
      match operator {
        Token::ShiftLeft => Value::Number(((left_i) << right_u) as f64),
        Token::ShiftRight => Value::Number(((left_i) >> right_u) as f64),
        Token::UnsignedShiftRight => Value::Number(((left_i as u32) >> right_u) as f64),
        Token::Or => Value::Number((left_i | right.to_number(self).unwrap_or(0.0) as i32) as f64),
        Token::ExclusiveOr => Value::Number((left_i ^ right.to_number(self).unwrap_or(0.0) as i32) as f64),
        Token::And => Value::Number((left_i & right.to_number(self).unwrap_or(0.0) as i32) as f64),
        _ => Value::NAN,
      }
    }

    // 执行方法调用表达式
    fn execute_compare_operator_expression(&mut self, left: &Value, right: &Value, operator: &Token) -> JSIResult<Value> {
      let left_number: f64;
      let right_number: f64;
      if let Some(num) = left.to_number(self) {
        left_number = num;
      } else {
        return Err(JSIError::new(JSIErrorType::SyntaxError, format!("Unexpected token '{:?}'", operator), 0, 0))
      }
      if let Some(num) = right.to_number(self) {
        right_number = num;
      } else {
        return Err(JSIError::new(JSIErrorType::SyntaxError, format!("Unexpected token '{:?}'", operator), 0, 0))
      }
      match operator {
        Token::Greater => Ok(Value::Boolean(left_number > right_number)),
        Token::GreaterOrEqual => Ok(Value::Boolean(left_number >= right_number)),
        Token::Less => Ok(Value::Boolean(left_number < right_number)),
        Token::LessOrEqual => Ok(Value::Boolean(left_number <= right_number)),
        _=> Err(JSIError::new(JSIErrorType::SyntaxError, format!("Unexpected token '{:?}'", operator), 0, 0)),
      }
    }

    // 执行方法调用表达式
    fn execute_call_expression(&mut self, expression: &CallExpression) -> JSIResult<Value> {
      let callee = self.execute_expression_info(expression.expression.as_ref())?;
      let mut arguments: Vec<Value> = vec![];
      for arg in expression.arguments.iter() {
        arguments.push(self.execute_expression(arg)?);
      }
      match &callee.value {
        Value::Function(function_object) => {
          let mut reference = None;
          if let Some(call_ref) = &callee.reference {
            reference = call_ref.to_weak_rc_object();
          }
          // TODO: call this
          return self.call_function_object(function_object.to_owned(), callee.reference, reference, arguments);
        },
        Value::RefObject(obj_ref) => {
          let obj = obj_ref.upgrade();
          if let Some(obj_rc) = obj {
            // 全局对象调用，对于 Number/Boolean/String 返回原始值
            let is_global_object = {
              let function_mut = obj_rc.borrow_mut();
              function_mut.get_inner_property_value(IS_GLOABL_OBJECT.to_string())
            };
            if let Some(_) = is_global_object {
              // 普通函数调用（不是 new），传递 false
              return callee.value.instantiate_object(self, arguments, false);
            }
          }
          Err(JSIError::new(JSIErrorType::TypeError, format!("{:?} is not a function", callee.access_path), 0, 0))
        },
        _ => {
          Err(JSIError::new(JSIErrorType::TypeError, format!("{:?} is not a function", callee.access_path), 0, 0))
        }
      }
    }

    // 执行赋值表达式
    fn execute_assign_expression(&mut self, expression: &AssignExpression) -> JSIResult<Value> {
      let mut left_info = self.execute_expression_info(&expression.left)?;
      let mut right_value = self.execute_expression(&expression.right)?;
      let mut oper = expression.operator.clone();
      let binary = match &oper {
        Token::AddAssign => {
          Some(Token::Plus)
        },
        Token::SubtractAssign => {
          Some(Token::Subtract)
        },
        Token::MultiplyAssign => {
          Some(Token::Multiply)
        },
        Token::SlashAssign => {
          Some(Token::Slash)
        },
        Token::RemainderAssign => {
          Some(Token::Remainder)
        },
        Token::AndAssign => {
          Some(Token::And)
        },
        Token::OrAssign => {
          Some(Token::Or)
        },
        Token::ExclusiveOrAssign => {
          Some(Token::ExclusiveOr)
        },
        Token::ShiftLeftAssign => {
          Some(Token::ShiftLeft)
        },
        Token::ShiftRightAssign => {
          Some(Token::ShiftRight)
        },
        Token::UnsignedShiftRightAssign => {
          Some(Token::UnsignedShiftRight)
        },
        _ => {
          None
        }
      };
      if let Some(operator) = binary {
        oper = Token::Assign;
        let binary_expression = BinaryExpression {
          left: expression.left.clone(),
          right: expression.right.clone(),
          operator: operator
        };
        right_value = self.execute_binary_expression(&binary_expression)?;
      }
      match oper {
        Token::Assign => {
          left_info.set_value(self, right_value.clone())?;
          Ok(left_info.value)
        },
        _ => {
          Err(JSIError::new(JSIErrorType::SyntaxError, String::from("todo: unsupported operator"), 0, 0))
        }
      }
    }

    fn execute_prefix_unary_bytecode(&mut self, operator: &str) -> ValueInfo {
      // 获取栈顶的值
      let mut value_info = self.stack.pop().unwrap();
      let value = value_info.value.clone();
      let new_value_info =  match operator {
        // Token::Not | Token::BitwiseNot | Token::Plus | Token::Subtract
        "!" => {
          Value::Boolean(!value.to_boolean(self)).to_value_info()
        },
        "+" => {
          let value_number = value.to_number(self);
          if let Some(num) = value_number {
            Value::Number(num).to_value_info()
          } else {
            Value::NAN.to_value_info()
          }
        },
        "-" => {
          let value_number = value.to_number(self);
          if let Some(num) = value_number {
            Value::Number(-num).to_value_info()
          } else {
            Value::NAN.to_value_info()
          }
        },
        // Token::Typeof | Token::Void
        "typeof" => {
          Value::String(value.type_of()).to_value_info()
        },
        "void" => {
          Value::Undefined.to_value_info()
        },
        "++" => {
          let value_number = value.to_number(self);
          if let Some(num) = value_number {
            let new_value = Value::Number(num + 1f64);
            value_info.set_value(self, new_value.clone());
            new_value.to_value_info()
          } else {
            Value::NAN.to_value_info()
          }
        },
        "--" => {
          let value_number = value.to_number(self);
          if let Some(num) = value_number {
            let new_value = Value::Number(num - 1f64);
            value_info.set_value(self, new_value.clone());
            new_value.to_value_info()
          } else {
            Value::NAN.to_value_info()
          }
        },
        "await" => {
          // await in bytecode context
          match &value {
            Value::Promise(promise_rc) => {
              let promise_ref = promise_rc.borrow();
              let state = promise_ref.get_inner_property_value(String::from("[[PromiseState]]")).unwrap_or(Value::Undefined);

              if let Value::String(state_str) = state {
                if state_str == "fulfilled" {
                  let value = promise_ref.get_inner_property_value(String::from("[[PromiseFulfilledValue]]")).unwrap_or(Value::Undefined);
                  value.to_value_info()
                } else if state_str == "rejected" {
                  let _reason = promise_ref.get_inner_property_value(String::from("[[PromiseRejectedReason]]")).unwrap_or(Value::Undefined);
                  Value::Undefined.to_value_info()
                } else {
                  Value::Undefined.to_value_info()
                }
              } else {
                Value::Undefined.to_value_info()
              }
            },
            _ => {
              value_info
            }
          }
        },
        "~" => {
          // Bitwise NOT: ~x = -(x + 1)
          let value_number = value.to_number(self);
          if let Some(num) = value_number {
            // JavaScript 位运算将数值转换为 32 位整数
            let int_value = num as i32;
            Value::Number((!int_value) as f64).to_value_info()
          } else {
            Value::NAN.to_value_info()
          }
        },
        "delete" => {
          // delete in bytecode context
          if let Some(reference) = &value_info.reference {
            match reference {
              Value::Scope(_) => {
                // 不能删除变量
                Value::Boolean(false).to_value_info()
              },
              _ => {
                if let Some(name) = &value_info.name {
                  let obj = reference.to_object(self);
                  let deleted = obj.borrow_mut().delete_property(name.clone());
                  Value::Boolean(deleted).to_value_info()
                } else {
                  Value::Boolean(false).to_value_info()
                }
              }
            }
          } else {
            Value::Boolean(true).to_value_info()
          }
        },
        _ => {
          println!("Unsupported prefix unary operator: {}", operator);
          Value::Undefined.to_value_info()
        }
      };
      return new_value_info;
    }
    // 执行 ++i --i
    fn execute_prefix_unary_expression(&mut self, expression: &PrefixUnaryExpression) -> JSIResult<Value> {

      let operand_info = self.execute_expression_info(&expression.operand);
      if &Token::Typeof == &expression.operator {
        if let Err(_) = operand_info {
          return Ok(Value::String(String::from("undefined")));
        }
      }
      let mut operand_info = operand_info?;
      match &expression.operator {
        Token::Typeof => {
          Ok(Value::String(operand_info.value.type_of()))
        },
        Token::Void => {
          Ok(Value::Undefined)
        },
        Token::Not => {

          Ok(Value::Boolean(!operand_info.value.to_boolean(self)))
        },
        Token::Await => {
          // await expression - handle Promise
          match &operand_info.value {
            Value::Promise(promise_rc) => {
              let promise_ref = promise_rc.borrow();
              let state = promise_ref.get_inner_property_value(String::from("[[PromiseState]]")).unwrap_or(Value::Undefined);

              if let Value::String(state_str) = state {
                if state_str == "fulfilled" {
                  // Return the fulfilled value
                  let value = promise_ref.get_inner_property_value(String::from("[[PromiseFulfilledValue]]")).unwrap_or(Value::Undefined);
                  Ok(value)
                } else if state_str == "rejected" {
                  // Throw the rejection reason
                  let reason = promise_ref.get_inner_property_value(String::from("[[PromiseRejectedReason]]")).unwrap_or(Value::Undefined);
                  Err(JSIError::new(JSIErrorType::Unknown, format!("{:?}", reason), 0, 0))
                } else {
                  Err(create_await_suspend_error(Value::Promise(Rc::clone(promise_rc))))
                }
              } else {
                Ok(Value::Undefined)
              }
            },
            _ => {
              // Non-Promise values are returned as-is
              Ok(operand_info.value)
            }
          }
        },
        Token::Delete => {
          // delete expression - delete a property from an object
          // 需要检查 operand_info 是否有 reference 和 name
          if let Some(reference) = &operand_info.reference {
            match reference {
              Value::Scope(_) => {
                // 不能删除变量，返回 false
                Ok(Value::Boolean(false))
              },
              _ => {
                // 删除对象属性
                if let Some(name) = &operand_info.name {
                  let obj = reference.to_object(self);
                  let deleted = obj.borrow_mut().delete_property(name.clone());
                  Ok(Value::Boolean(deleted))
                } else {
                  Ok(Value::Boolean(false))
                }
              }
            }
          } else {
            // 没有引用，返回 true
            Ok(Value::Boolean(true))
          }
        },
        _ => {
          let value_number = operand_info.value.to_number(self);
          let value = if let Some(new_value) = value_number {
            let mut new_value = new_value;
            let mut is_need_set_value = false;
            match &expression.operator {
              Token::Increment => {
                new_value = new_value + 1f64;
                is_need_set_value = true;
              },
              Token::Decrement => {
                new_value = new_value - 1f64;
                is_need_set_value = true;
              },
              Token::Subtract => {
                new_value = -new_value;
              },
              Token::Plus => {
                new_value = new_value;
              },
              Token::BitwiseNot => {
                // JavaScript 位运算将数值转换为 32 位整数
                let int_value = new_value as i32;
                new_value = (!int_value) as f64;
              },
              _ => {}
            }
            let value = Value::Number(new_value);
            if is_need_set_value {
              operand_info.set_value(self, value.clone())?;
            }
            value
          } else {
            Value::NAN
          };
          
          Ok(value)
        }
      }

      
    }

    // 执行 i++ i--
    fn execute_postfix_unary_expression(&mut self, expression: &PostfixUnaryExpression) -> JSIResult<Value> {
      let mut operand_info = self.execute_expression_info(&expression.operand)?;
      let origin_value = operand_info.value.clone();
      let value_number = origin_value.to_number(self);
      let value = if let Some(new_value) = value_number {
        let mut new_value = new_value;
        match &expression.operator {
            Token::Increment => {
              new_value = new_value + 1f64;
            },
            Token::Decrement => {
              new_value = new_value - 1f64;
            },
            _ => {}
        }
        Value::Number(new_value)
      } else {
        Value::NAN
      };
      operand_info.set_value(self, value)?;
      Ok(origin_value)
    }

    // 处理循环中的中断（break/continue/return）
    // 返回应该采取的动作，需要传播时设置 outer_interrupt
    fn handle_loop_interrupt(
      interrupt_value: &Value,
      label: &Option<String>,
      handle_return: bool,
      outer_interrupt: &mut Value,
    ) -> LoopInterruptAction {
      if let Value::Interrupt(token, expr) = interrupt_value {
        if token == &Token::Break {
          if let Expression::Identifier(identifier) = expr {
            if let Some(last_label_str) = label {
              if *last_label_str == identifier.literal {
                // break 当前循环
                return LoopInterruptAction::Break;
              }
            }
            // 向上传播
            *outer_interrupt = interrupt_value.clone();
            return LoopInterruptAction::BreakAndPropagate;
          }
          return LoopInterruptAction::Break;
        } else if token == &Token::Continue {
          if let Expression::Identifier(identifier) = expr {
            if let Some(last_label_str) = label {
              if *last_label_str == identifier.literal {
                // continue 当前循环
                return LoopInterruptAction::Continue;
              }
            }
            // 向上传播并退出
            *outer_interrupt = interrupt_value.clone();
            return LoopInterruptAction::BreakAndPropagate;
          }
          return LoopInterruptAction::Continue;
        } else if token == &Token::Return && handle_return {
          *outer_interrupt = interrupt_value.clone();
          return LoopInterruptAction::BreakAndPropagate;
        }
      }
      LoopInterruptAction::Continue
    }

    // 执行循环
    fn execute_for(&mut self, for_statment: &ForStatement, _: &mut Value, _: &mut Value, interrupt: &mut Value, call_options: CallStatementOptions) -> JSIResult<bool> {
      let mut is_change_scope = false;
      let initializer = *for_statment.initializer.clone();
      let mut for_result = Value::Undefined;
      let mut for_last_statement_value = Value::Undefined;
      let mut for_interrupt = Value::Undefined;
      // 使用传入的标签
      let for_call_options = CallStatementOptions {
        label: call_options.label.clone(),
      };
      if let Statement::Var(var) = &initializer  {
        if var.flag == VariableFlag::Var {
          self.call_statement(&initializer, &mut for_result, &mut for_last_statement_value, &mut for_interrupt, for_call_options)?;
        } else if var.flag == VariableFlag::Let || var.flag == VariableFlag::Const {
          self.switch_scope(Some(Rc::clone(&self.cur_scope)));
          is_change_scope = true;
          self.call_statement(&initializer, &mut for_result, &mut for_last_statement_value, &mut for_interrupt, for_call_options)?;
        }
      } else if let Statement::Unknown = &initializer {
        // nothing to do
      } else {
        self.call_statement(&initializer, &mut for_result, &mut for_last_statement_value, &mut for_interrupt, for_call_options)?;
      }

      if !is_change_scope {
        self.switch_scope(Some(Rc::clone(&self.cur_scope)));
      }

      loop {
        if !for_statment.post_judgment {
          let condition = &for_statment.condition;
          
          if let Expression::Unknown = condition {
            // nothing to do
          } else {
            let value = self.execute_expression(condition)?;
            if !value.to_boolean(self) {
              break;
            }
          }
        }
        
        // TODO: expression
        if let Statement::Block(block) = for_statment.statement.as_ref() {
          let result = self.call_block(&vec![], &block.statements)?;

          let for_interrupt = result.2.clone();
          let action = Self::handle_loop_interrupt(&for_interrupt, &call_options.label, true, interrupt);
          if action == LoopInterruptAction::Break || action == LoopInterruptAction::BreakAndPropagate {
            break;
          }
        }

        let incrementor = &for_statment.incrementor;
        if let Expression::Unknown = incrementor {
          // nothing to do
        } else {
          self.execute_expression(incrementor)?;
        }

        // post judegment: for do while
        if for_statment.post_judgment {
          let condition = &for_statment.condition;
        
          if let Expression::Unknown = condition {
            // nothing to do
          } else {
            let value = self.execute_expression(condition)?;
            if !value.to_boolean(self) {
              break;
            }
          }
        }
      }
      self.close_scope();
      Ok(true)
    }

    // 执行 for-in 循环
    fn execute_for_in(&mut self, for_in_statement: &ForInStatement, _: &mut Value, _: &mut Value, interrupt: &mut Value, call_options: CallStatementOptions) -> JSIResult<bool> {
      // Create scope for the loop variable
      self.switch_scope(Some(Rc::clone(&self.cur_scope)));

      // Declare the variable in the loop scope
      let variable_name = match &for_in_statement.variable {
        Expression::Identifier(id) => id.literal.clone(),
        _ => String::new(),
      };

      // Get the object to iterate over
      let object_value = self.execute_expression(&for_in_statement.object)?;
      let object = object_value.to_object(self);

      // Get enumerable properties
      let properties: Vec<String> = {
        let obj_ref = object.borrow();
        obj_ref.property.keys().filter(|key| {
          obj_ref.property.get(*key).map_or(false, |prop| prop.enumerable)
        }).cloned().collect()
      };

      // Iterate over each property
      for key in properties {
        // Set the variable to the current key
        (*self.cur_scope).borrow_mut().set_value(variable_name.clone(), Value::String(key.clone()), for_in_statement.var_flag == VariableFlag::Const);

        // Execute the loop body
        if let Statement::Block(block) = for_in_statement.statement.as_ref() {
          let result = self.call_block(&vec![], &block.statements)?;

          let for_interrupt = result.2.clone();
          let action = Self::handle_loop_interrupt(&for_interrupt, &call_options.label, true, interrupt);
          if action == LoopInterruptAction::Break || action == LoopInterruptAction::BreakAndPropagate {
            break;
          }
        }
      }

      self.close_scope();
      Ok(true)
    }

    // 执行 for-of 循环
    fn execute_for_of(&mut self, for_of_statement: &ForOfStatement, _: &mut Value, _: &mut Value, interrupt: &mut Value, call_options: CallStatementOptions) -> JSIResult<bool> {
      // Create scope for the loop variable
      self.switch_scope(Some(Rc::clone(&self.cur_scope)));

      // Declare the variable in the loop scope
      let variable_name = match &for_of_statement.variable {
        Expression::Identifier(id) => id.literal.clone(),
        _ => String::new(),
      };

      // Get the object to iterate over
      let object_value = self.execute_expression(&for_of_statement.object)?;

      // Get the iterator values based on the object type
      let values: Vec<Value> = match &object_value {
        Value::Array(arr) => {
          let arr_ref = arr.borrow();
          let mut vals = vec![];
          // Get array elements in order
          let length = arr_ref.get_value("length".to_string());
          if let Value::Number(len) = length {
            for i in 0..(len as usize) {
              vals.push(arr_ref.get_value(i.to_string()));
            }
          }
          vals
        },
        Value::String(s) => {
          s.chars().map(|c| Value::String(c.to_string())).collect()
        },
        Value::Object(obj) => {
          // For objects, iterate over values
          let obj_ref = obj.borrow();
          let mut vals = vec![];
          for key in obj_ref.property.keys() {
            if obj_ref.property.get(key).map_or(false, |prop| prop.enumerable) {
              vals.push(obj_ref.get_value(key.clone()));
            }
          }
          vals
        },
        _ => {
          // For other types, try to get an iterator
          vec![]
        }
      };

      // Iterate over each value
      for value in values {
        // Set the variable to the current value
        (*self.cur_scope).borrow_mut().set_value(variable_name.clone(), value.clone(), for_of_statement.var_flag == VariableFlag::Const);

        // Execute the loop body
        if let Statement::Block(block) = for_of_statement.statement.as_ref() {
          let result = self.call_block(&vec![], &block.statements)?;

          let for_interrupt = result.2.clone();
          let action = Self::handle_loop_interrupt(&for_interrupt, &call_options.label, true, interrupt);
          if action == LoopInterruptAction::Break || action == LoopInterruptAction::BreakAndPropagate {
            break;
          }
        }
      }

      self.close_scope();
      Ok(true)
    }


    // 执行循环
    fn execute_switch(&mut self, switch_statment: &SwitchStatement, _: &mut Value, _: &mut Value, _: &mut Value, _: CallStatementOptions) -> JSIResult<bool> {
      let value = self.execute_expression(&switch_statment.condition).unwrap();
      
      let mut matched: i32 = switch_statment.default_index;
      let clause_len = switch_statment.clauses.len();
      for case_index in 0..clause_len {
        if case_index as i32 == switch_statment.default_index {
          continue;
        }
        let case = &switch_statment.clauses[case_index];
        if let Some(condition) = &case.condition {
          let case_value = self.execute_expression(condition).unwrap();
          if case_value.is_equal_to(self, &value, true) {
            matched = case_index as i32;
          }
        }
      }

      for case_index in (matched as usize)..clause_len {
        let case = &switch_statment.clauses[case_index];
        let result = self.call_block(&vec![], &case.statements)?;
        if let Value::Interrupt(token, _) = result.2 {
          if token == Token::Break {
            break;
          }
        }
      }
      Ok(true)
    }

    fn execute_new_expression(&mut self, new_object: &NewExpression) -> JSIResult<Value> {
      let constructor = self.execute_expression_info(new_object.expression.as_ref())?;
      let mut arguments: Vec<Value> = vec![];
      for element in &new_object.arguments {
        arguments.push(self.execute_expression(element)?);
      }

      // new function
      if let Value::Function(function_declare) = &constructor.value {
        // 首先从 property map 中读取 prototype（支持用户自定义 prototype）
        let prototype = {
          let func_clone = Rc::clone(function_declare);
          let func_borrow = func_clone.borrow();
          // 优先从 property map 中读取 prototype，支持用户自定义 prototype 赋值
          if let Some(prop_value) = func_borrow.property.get("prototype") {
            match &prop_value.value {
              Value::Object(obj_rc) => Some(Rc::clone(obj_rc)),
              Value::Array(obj_rc) => Some(Rc::clone(obj_rc)),
              Value::Function(obj_rc) => Some(Rc::clone(obj_rc)),
              Value::RefObject(weak) => weak.upgrade(),
              _ => func_borrow.prototype.clone(),
            }
          } else {
            func_borrow.prototype.clone()
          }
        };

        if let Some(proto) = prototype {
          let obj = create_object(self, ClassType::Object, None);
           // 绑定当前对象的原型
           {
            let obj_clone = Rc::clone(&obj);
            let mut obj_borrowed = obj_clone.borrow_mut();
            obj_borrowed.set_inner_property_value(PROTO_PROPERTY_NAME.to_string(), Value::RefObject(Rc::downgrade(&proto)));
           }

           // 执行构造函数
          self.call_function_object(Rc::clone(function_declare), Some(Value::Object(Rc::clone(&obj))), None, arguments)?;
          return Ok(Value::Object(obj))
        }
      }

      let obj = constructor.value.instantiate_object(self, arguments, true);
      if let Ok(obj) = obj {
        return Ok(obj)
      }

      return Err(JSIError::new(JSIErrorType::TypeError, format!("{} is not a constructor", constructor.access_path), 0, 0))
    }

    fn new_object(&mut self, expression: &ObjectLiteral) -> JSIResult<Value> {
      // 获取 object 实例
      let object = create_object(self, ClassType::Object, None);
      let object_clone = Rc::clone(&object);
      let mut object_mut = (*object_clone).borrow_mut();
      // 绑定属性
      let mut normal_propertys: Vec<(String, Value)> = vec![];
      for property_index in 0..expression.properties.len() {
        let property = &expression.properties[property_index];
        let name = self.execute_expression(&property.name)?.to_string(self);
        let mut initializer = self.execute_expression(&property.initializer)?;
        initializer.bind_name(name.clone());
        // ComputedPropertyName 优先级更高，影响 object 的属性顺序
        if let Expression::ComputedPropertyName(_) = *property.name {
          object_mut.define_property(name, Property {
            enumerable: true,
            value: initializer,
          });
        } else {
          normal_propertys.push((name, initializer));
        }
      }

      for property_index in 0..normal_propertys.len() {
        let property = normal_propertys[property_index].to_owned();
        object_mut.define_property(property.0, Property {
          enumerable: true,
          value: property.1,
        });
      }
      Ok(Value::Object(object))
    }

    fn new_array(&mut self, expression: &ArrayLiteral) -> JSIResult<Value> {
      let mut values = Vec::with_capacity(expression.elements.len());
      for element in &expression.elements {
        values.push(self.execute_expression(element)?);
      }
      Ok(create_array_from_values(self, values))
    }

    pub fn call_function_with_bytecode(&mut self, function_define: Rc<RefCell<Object>>, call_this: Option<Value>, reference: Option<Weak<RefCell<Object>>>, args: Vec<ValueInfo>) -> JSIResult<Value> {
      // 获取 function 定义
      let function_define_value = (*function_define).borrow_mut().get_initializer().unwrap();
      // 获取 function 调用的 this
      let this_obj = match (*function_define).borrow_mut().get_inner_property_value(String::from("this")) {
        Some(bind_this_value) => bind_this_value,
        _ =>{
          if let Some(call_this_value) = call_this {
            call_this_value
          } else {
            Value::Undefined
          }
        }
      };

      // 处理绑定的参数 (bind)
      let mut final_args = args;
      if let Some(bound_args_value) = (*function_define).borrow().get_inner_property_value(String::from("bound_args")) {
        if let Value::Array(arr_obj) = bound_args_value {
          let arr = arr_obj.borrow();
          if let Value::Number(len) = arr.get_property_value(String::from("length")) {
            let mut bound_args: Vec<ValueInfo> = Vec::new();
            for i in 0..(len as usize) {
              let val = arr.get_property_value(i.to_string());
              if !matches!(val, Value::Undefined) {
                bound_args.push(val.to_value_info());
              }
            }
            bound_args.extend(final_args);
            final_args = bound_args;
          }
        }
      }

      // 内置方法
      if let Statement::BuiltinFunction(builtin_function) = *function_define_value.clone() {
        let func_name = get_builtin_function_name(self, &function_define);
        let mut ctx = CallContext{
          ctx: self,
          this: this_obj,
          reference: Some(Rc::downgrade(&function_define)),
          func_name,
        };
        let arguments = final_args.iter().map(|info| info.value.clone()).collect::<Vec<Value>>();
        let builtin_res = (builtin_function)(&mut ctx, arguments)?;
        self.stack.push(builtin_res.to_value_info());
        return Ok(Value::Undefined);
      }

      // 检查是否为箭头函数或无 bytecode 的函数
      let function_declaration = match &*function_define_value {
        Statement::Function(func) => Some(func.clone()),
        _ => None,
      };

      // 获取 function 的 bytecode
      let bytecode_list_value =  (*function_define).borrow_mut().get_inner_property_value(String::from("bytecode")).unwrap();
      let bytecode_list = match bytecode_list_value {
        Value::ByteCode(bytecode_list) => bytecode_list,
        _ => Rc::from([]),
      };

      // 判断是否需要通过 bytecode 执行（有 bytecode 且不是箭头函数）
      let use_bytecode_execution = bytecode_list.len() > 0 && function_declaration.as_ref().map_or(true, |f| !f.is_arrow);

       // 创建新的执行作用域
      let define_scope = (*function_define).borrow_mut().get_inner_property_value(String::from("define_scope"));
      let mut define_scope_value = None;
      if let Some(scope_value) = define_scope {
        if let Value::Scope(scope) = scope_value {
          define_scope_value = Some(scope);
        }
      }
      self.switch_scope(define_scope_value);

      let argument_object = create_object(self, ClassType::Object, None);
      {
        let argument_object_rc = Rc::clone(&argument_object);
        let mut argument_object_mut = argument_object_rc.borrow_mut();
        argument_object_mut.define_property(String::from("length"),  Property { enumerable: false, value: Value::Number(final_args.len() as f64) });
        let mut arguments_index = 0;
        for value_info in final_args.iter() {
          argument_object_mut.define_property(arguments_index.to_string(), Property { enumerable: true, value: value_info.value.clone() });
          arguments_index += 1
        }
      }

      (*self.cur_scope).borrow_mut().set_value(String::from("arguments"), Value::Object(argument_object), false);
      (*self.cur_scope).borrow_mut().this = Some(this_obj.clone());

      if use_bytecode_execution {
        // 使用 bytecode 执行（常规函数）
        (*self.cur_scope).borrow_mut().function_call_args = final_args.clone();
        let _ =  self.run_with_bytecode_list(0, &bytecode_list);
      } else if let Some(ref func_decl) = function_declaration {
        // 使用 function declaration 执行（箭头函数）
        let arguments: Vec<Value> = final_args.iter().map(|info| info.value.clone()).collect();
        // 绑定参数
        for parameter_index in 0..func_decl.parameters.len() {
          if parameter_index < arguments.len() {
            (*self.cur_scope).borrow_mut().set_value(func_decl.parameters[parameter_index].name.literal.clone(), arguments[parameter_index].clone(), false);
          } else {
            (*self.cur_scope).borrow_mut().set_value(func_decl.parameters[parameter_index].name.literal.clone(), Value::Undefined, false);
          }
        }
        // 执行 body
        let block_result = self.call_block(&func_decl.declarations, &func_decl.body.statements);
        // 将返回值推入栈中
        if let Ok((result_value, _, _)) = block_result {
          self.stack.push(result_value.to_value_info());
        }
      }

      self.close_scope();
      // 这个return 其实没啥用，都是走 stack
      Ok(Value::Undefined)
    }

    // 调用方法
    // call_this 指向调用时的 this
    // reference 指向
    pub fn call_function_object(&mut self, function_define: Rc<RefCell<Object>>, call_this: Option<Value>, reference: Option<Weak<RefCell<Object>>>, arguments: Vec<Value>) -> JSIResult<Value> {
      // 获取 function 定义
      let function_define_value = (*function_define).borrow_mut().get_initializer().unwrap();
      // 获取 function 调用的 this
      let this_obj = match (*function_define).borrow_mut().get_inner_property_value(String::from("this")) {
        Some(bind_this_value) => bind_this_value,
        _ =>{
          if let Some(call_this_value) = call_this {
            call_this_value
          } else {
            Value::Undefined
          }
        }
      };
     
      // 内置方法
      if let Statement::BuiltinFunction(builtin_function) = *function_define_value {
        let func_name = get_builtin_function_name(self, &function_define);
        let mut ctx = CallContext{
          ctx: self,
          this: this_obj,
          reference: Some(Rc::downgrade(&function_define)),
          func_name,
        };
        return (builtin_function)(&mut ctx, arguments);
      }

      let function_declaration =  match *function_define_value {
        Statement::Function(function_declaration) => Some(function_declaration),
        _ => None,
      }.unwrap();
      let async_result_promise = if function_declaration.is_async {
        Some(create_promise_helper(self))
      } else {
        None
      };
      // 创建新的执行作用域
      let define_scope = (*function_define).borrow_mut().get_inner_property_value(String::from("define_scope"));
      let mut define_scope_value = None;
      if let Some(scope_value) = define_scope {
        if let Value::Scope(scope) = scope_value {
          define_scope_value = Some(scope);
        }
      }
      self.switch_scope(define_scope_value);

      let argument_object = create_object(self, ClassType::Object, None);
      {
        let argument_object_rc = Rc::clone(&argument_object);
        let mut argument_object_mut = argument_object_rc.borrow_mut();
        argument_object_mut.define_property(String::from("length"),  Property { enumerable: false, value: Value::Number(arguments.len() as f64) });
        let mut arguments_index = 0;
        for value in arguments.iter() { 
          argument_object_mut.define_property(arguments_index.to_string(), Property { enumerable: true, value: value.clone() });
          arguments_index += 1
        }
      }
      (*self.cur_scope).borrow_mut().set_value(String::from("arguments"), Value::Object(argument_object), false);
      (*self.cur_scope).borrow_mut().this = Some(this_obj.clone());
      // 绑定参数
      for parameter_index in 0..function_declaration.parameters.len() {
        if parameter_index < arguments.len() {
          // TODO: 参数引用
          (*self.cur_scope).borrow_mut().set_value(function_declaration.parameters[parameter_index].name.literal.clone(), arguments[parameter_index].clone(), false);
        } else {
          (*self.cur_scope).borrow_mut().set_value(function_declaration.parameters[parameter_index].name.literal.clone(), Value::Undefined, false);
        }
      }
      // 执行 body
      let result = self.call_block(&function_declaration.declarations, &function_declaration.body.statements);
      self.close_scope();

      // Handle async function
      if function_declaration.is_async {
        let (promise, resolve_fn, reject_fn) = async_result_promise.unwrap();

        match result {
          Ok(val) => {
            let return_value = val.0;
            let _ = call_function_value(self, &resolve_fn, return_value);
          },
          Err(err) => {
            if err.error_type == JSIErrorType::Await {
              if let Some(Value::Promise(awaited_promise)) = err.value {
                let resume_callback = create_async_resume_callback(
                  self,
                  Rc::clone(&function_define),
                  this_obj.clone(),
                  &arguments,
                  resolve_fn.clone(),
                  reject_fn.clone(),
                );
                let mut then_ctx = CallContext {
                  ctx: self,
                  this: Value::Promise(Rc::clone(&awaited_promise)),
                  reference: None,
                  func_name: String::from("then"),
                };
                Object::call(&mut then_ctx, String::from("then"), vec![resume_callback, reject_fn.clone()])?;
              } else {
                let _ = call_function_value(self, &reject_fn, Value::String(err.message));
              }
            } else {
              let rejection_value = err.value.unwrap_or(Value::String(err.message));
              let _ = call_function_value(self, &reject_fn, rejection_value);
            }
          }
        }

        Ok(Value::Promise(promise))
      } else {
        Ok(result?.0)
      }
    }

    // 切换作用域
    fn switch_scope(&mut self, define_scope: Option<Rc<RefCell<Scope>>>) {
      // 创建新的作用域
      let mut new_scope = Scope::new();
      // 作用域的父级为定义是的作用域，而不是调用时的作用域
      new_scope.parent = define_scope;
      if let Some(scope) = &new_scope.parent {
        let rc = Rc::clone(scope);
        let scope = rc.borrow();
        new_scope.labels = scope.labels.clone();
      }
      // 添加调用时的来源作用域，调用完成之后得关闭当前作用域，回到调用时的作用域
      new_scope.from = Some(Rc::clone(&self.cur_scope));
      let scope_rc = Rc::new(RefCell::new(new_scope));
      let rc = Rc::clone(&scope_rc);
      (*self.cur_scope).borrow_mut().childs.push(scope_rc);
      self.cur_scope = rc;
    }

    // 退出作用域
    fn close_scope(&mut self) {
      let cur = Rc::clone(&self.cur_scope);
      let cur_rc = cur.borrow();
      if let Some(parent_scope_rc) = &cur_rc.from {
        let len = (*parent_scope_rc).borrow_mut().childs.len();
        let mut cur_scope_index = len;
        for index in 0..len {
          if (*parent_scope_rc).borrow_mut().childs[index].borrow().id == self.cur_scope.borrow().id {
            cur_scope_index = index;
            break;
          }
        }
        if cur_scope_index != len {
          (*parent_scope_rc).borrow_mut().childs.remove(cur_scope_index);
        }
        // 回到父级作用域
        self.cur_scope = Rc::clone(parent_scope_rc);
      }
    }

    // 初始化，主要是挂载全局对象
    fn init(&mut self) {
      // 挂载全局对象
      {
        let mut global_scope = self.scope.borrow_mut();
        global_scope.set_value(String::from("globalThis"), Value::RefObject(Rc::downgrade(&self.global)), true);
      }

      for name in GLOBAL_OBJECT_NAME_LIST.iter() {
        let object_type_name = name.to_string();
        let object = get_global_object(self, object_type_name.clone());
        let mut global_scope = self.scope.borrow_mut();
        global_scope.set_value(object_type_name, Value::RefObject(Rc::downgrade(&object)), true);
      }
      let console = create_console(self);
      let mut global_scope = self.scope.borrow_mut();
      global_scope.set_value(String::from("console"), Value::Object(console), true);

      // 注册全局函数 parseInt 和 parseFloat
      {
        let global_this = Rc::clone(&self.global);
        let global_mut = global_this.borrow();
        if let Some(parse_int) = global_mut.property.get("parseInt") {
          global_scope.set_value(String::from("parseInt"), parse_int.value.clone(), true);
        }
        if let Some(parse_float) = global_mut.property.get("parseFloat") {
          global_scope.set_value(String::from("parseFloat"), parse_float.value.clone(), true);
        }
        if let Some(is_nan) = global_mut.property.get("isNaN") {
          global_scope.set_value(String::from("isNaN"), is_nan.value.clone(), true);
        }
        if let Some(is_finite) = global_mut.property.get("isFinite") {
          global_scope.set_value(String::from("isFinite"), is_finite.value.clone(), true);
        }
        // 直接设置 NaN 和 Infinity，因为 Value::NAN 是特殊类型
        global_scope.set_value(String::from("NaN"), Value::NAN, true);
        global_scope.set_value(String::from("Infinity"), Value::Number(f64::INFINITY), true);
      }
    }
    // 获取当前调用栈
    // fn get_current_stack() {

    // }
} 



pub type CallbackFunction = dyn Fn(&mut Context)-> JSIResult<Value>;