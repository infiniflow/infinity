package infinity

import (
	"context"
	"fmt"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

func toCreateConflict(conflictType ConflictType) (thriftapi.CreateConflict, error) {
	switch conflictType {
	case ConflictTypeIgnore:
		return thriftapi.CreateConflict_Ignore, nil
	case ConflictTypeError:
		return thriftapi.CreateConflict_Error, nil
	case ConflictTypeReplace:
		return thriftapi.CreateConflict_Replace, nil
	default:
		return 0, NewInfinityException(int(ErrorCodeInvalidConflictType), "Invalid conflict type")
	}
}

func toDropConflict(conflictType ConflictType, message string) (thriftapi.DropConflict, error) {
	switch conflictType {
	case ConflictTypeIgnore:
		return thriftapi.DropConflict_Ignore, nil
	case ConflictTypeError:
		return thriftapi.DropConflict_Error, nil
	default:
		return 0, NewInfinityException(int(ErrorCodeInvalidConflictType), message)
	}
}

func parseConstraint(constraint ColumnConstraint) (thriftapi.Constraint, error) {
	switch constraint {
	case ConstraintPrimaryKey:
		return thriftapi.Constraint_PrimaryKey, nil
	case ConstraintNotNull:
		return thriftapi.Constraint_NotNull, nil
	case ConstraintNull:
		return thriftapi.Constraint_Null, nil
	case ConstraintUnique:
		return thriftapi.Constraint_Unique, nil
	default:
		return 0, NewInfinityException(int(ErrorCodeInvalidConstraintType), fmt.Sprintf("Invalid constraint type: %s", constraint))
	}
}

func buildColumnDefs(columnsDefinition TableSchema) ([]*thriftapi.ColumnDef, error) {
	columnDefs := make([]*thriftapi.ColumnDef, 0, len(columnsDefinition))
	for index, columnInfo := range columnsDefinition {
		colDef := thriftapi.NewColumnDef()
		colDef.ID = int32(index)
		colDef.Name = columnInfo.Name
		colDef.Comment = columnInfo.Comment
		if columnInfo.TypeOptions != "" {
			colDef.Comment = "infinity:type_options=" + columnInfo.TypeOptions
		}

		dataType, err := parseDataType(columnInfo.DataType)
		if err != nil {
			return nil, NewInfinityException(int(ErrorCodeInvalidDataType), fmt.Sprintf("Invalid data type for column %s: %v", columnInfo.Name, err))
		}
		colDef.DataType = dataType

		constraints := make([]thriftapi.Constraint, 0, len(columnInfo.Constraints))
		for _, constraint := range columnInfo.Constraints {
			thriftConstraint, err := parseConstraint(constraint)
			if err != nil {
				return nil, err
			}
			constraints = append(constraints, thriftConstraint)
		}
		colDef.Constraints = constraints

		constExpr, err := ParseConstantValue(columnInfo.Default)
		if err != nil {
			return nil, NewInfinityException(int(ErrorCodeInvalidParameterValue), fmt.Sprintf("Invalid default value for column %s: %v", columnInfo.Name, err))
		}
		colDef.ConstantExpr = constExpr

		columnDefs = append(columnDefs, colDef)
	}
	return columnDefs, nil
}

type thriftResponse interface {
	GetErrorCode() int64
	GetErrorMsg() string
}

func callThrift[Resp thriftResponse](action string, call func() (Resp, error)) (Resp, error) {
	var zero Resp
	resp, err := call()
	if err != nil {
		return zero, NewInfinityException(transportErrorCode(err), fmt.Sprintf("Failed to %s: %v", action, err))
	}
	if resp.GetErrorCode() != 0 {
		return zero, NewInfinityException(int(resp.GetErrorCode()), fmt.Sprintf("Failed to %s: %s", action, resp.GetErrorMsg()))
	}
	return resp, nil
}

func callThriftMethod[Req any, Resp thriftResponse](
	action string,
	method func(context.Context, *Req) (Resp, error),
	req *Req,
) (Resp, error) {
	resp, err := method(context.Background(), req)
	var zero Resp
	if err != nil {
		return zero, NewInfinityException(
			transportErrorCode(err),
			fmt.Sprintf("Failed to %s: %v", action, err),
		)
	}
	if resp.GetErrorCode() != 0 {
		return zero, NewInfinityException(
			int(resp.GetErrorCode()),
			fmt.Sprintf("Failed to %s: %s", action, resp.GetErrorMsg()),
		)
	}
	return resp, nil
}
